use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio_stream::Stream;
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use ironkata_proto::machine::machine_service_server::MachineService;
use ironkata_proto::machine::*;

use crate::ca_rotation::AcceptedCAs;
use crate::events::EventBus;
use crate::rbac::{require_role, Role};

type LogsStream = Pin<Box<dyn Stream<Item = Result<LogEvent, Status>> + Send>>;
type StatsStream = Pin<Box<dyn Stream<Item = Result<StatsEvent, Status>> + Send>>;
type UpgradeStream = Pin<Box<dyn Stream<Item = Result<UpgradeEvent, Status>> + Send>>;
type EventsStream = Pin<Box<dyn Stream<Item = Result<MachineEvent, Status>> + Send>>;
type RotateCAStream = Pin<Box<dyn Stream<Item = Result<RotateCaEvent, Status>> + Send>>;

use rcgen::{CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, KeyUsagePurpose};
use time::OffsetDateTime;

pub struct MachineServiceImpl {
    pub maintenance: Arc<AtomicBool>,
    pub event_bus: Arc<EventBus>,
    pub accepted_cas: AcceptedCAs,
    pub pki_dir: PathBuf,
    pub data_root: PathBuf,
}

impl MachineServiceImpl {
    pub fn new(event_bus: Arc<EventBus>, pki_dir: PathBuf) -> Self {
        let active = std::path::Path::new("/run/ironkata/maintenance").exists();
        if active {
            warn!("maintenance mode active (detected /run/ironkata/maintenance)");
        }
        // data_root is pki_dir's parent (data_root/pki → data_root)
        let data_root = pki_dir
            .parent()
            .unwrap_or(std::path::Path::new("/var/lib/ironkata"))
            .to_path_buf();
        Self {
            maintenance: Arc::new(AtomicBool::new(active)),
            event_bus,
            accepted_cas: AcceptedCAs::load_from_disk(),
            pki_dir,
            data_root,
        }
    }
}

impl Default for MachineServiceImpl {
    fn default() -> Self {
        Self::new(Arc::new(EventBus::new()), PathBuf::from("/var/lib/ironkata/pki"))
    }
}

/// Extract the caller's role from the request extension set by the interceptor.
fn caller_role<T>(req: &Request<T>) -> Option<Role> {
    req.extensions()
        .get::<crate::interceptor::CallerIdentity>()
        .and_then(|id| id.role)
}

#[tonic::async_trait]
impl MachineService for MachineServiceImpl {
    async fn get_version(
        &self,
        _req: Request<VersionRequest>,
    ) -> Result<Response<VersionResponse>, Status> {
        Ok(Response::new(VersionResponse {
            version: env!("CARGO_PKG_VERSION").into(),
            build_hash: option_env!("GIT_HASH").unwrap_or("dev").into(),
            kernel_version: read_kernel_version(),
            arch: std::env::consts::ARCH.into(),
        }))
    }

    async fn get_config(
        &self,
        _req: Request<GetConfigRequest>,
    ) -> Result<Response<GetConfigResponse>, Status> {
        let hostname = hostname_or_unknown();
        let config_yaml = tokio::fs::read_to_string("/etc/ironkata/config.yaml")
            .await
            .unwrap_or_default();

        Ok(Response::new(GetConfigResponse {
            hostname,
            config_yaml,
        }))
    }

    /// Apply machine configuration.
    ///
    /// Modes:
    ///   REBOOT   (0) — write config and flag reboot
    ///   NO_REBOOT(1) — write config and apply live changes (hostname etc.)
    ///   STAGED   (2) — write to /run/ironkata/staged-config.yaml, apply at next boot
    ///   DRY_RUN  (3) — validate only, no disk writes
    async fn apply_config(
        &self,
        req: Request<ApplyConfigRequest>,
    ) -> Result<Response<ApplyConfigResponse>, Status> {
        require_role(caller_role(&req), Role::Admin)?;

        let params = req.into_inner();
        let mode = params.mode;
        let warnings_as_errors = params.warnings_as_errors;
        let expected_generation = params.expected_generation;

        let proposed_config =
            ironkata_common::machine_config::parse_machine_config(&params.config_yaml)
                .map_err(|e| Status::invalid_argument(format!("config parse error: {e}")))?;

        let warnings = ironkata_common::machine_config::validate(&proposed_config)
            .map_err(|e| Status::invalid_argument(format!("config validation error: {e}")))?;

        if warnings_as_errors && !warnings.is_empty() {
            return Err(Status::invalid_argument(format!(
                "config rejected (warnings-as-errors): {}",
                warnings.join("; ")
            )));
        }

        // Read the generation counter from disk.
        let gen_path = self.data_root.join("config.generation");
        let current_gen: u64 = std::fs::read_to_string(&gen_path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);

        if expected_generation != 0 && expected_generation != current_gen {
            return Err(Status::aborted(format!(
                "config generation mismatch: expected {}, current {}",
                expected_generation, current_gen
            )));
        }
        let new_gen = current_gen + 1;

        // Load current config for diff (best-effort; ignore if file missing).
        let current_config_yaml = tokio::fs::read_to_string("/etc/ironkata/config.yaml")
            .await
            .unwrap_or_default();
        let current_config =
            ironkata_common::machine_config::parse_machine_config(&current_config_yaml)
                .unwrap_or_default();

        // DRY_RUN = 3
        if mode == 3 {
            info!("apply_config dry-run: config valid");
            let diffs = ironkata_common::machine_config::diff(&current_config, &proposed_config);
            let diff_summary = format_diff_summary(&diffs);
            return Ok(Response::new(ApplyConfigResponse {
                accepted: true,
                message: "dry-run: config is valid".to_string(),
                warnings,
                generation: current_gen,
                diff_summary,
            }));
        }

        // STAGED = 2
        if mode == 2 {
            let staged_path = "/run/ironkata/staged-config.yaml";
            tokio::fs::create_dir_all("/run/ironkata").await.ok();
            tokio::fs::write(staged_path, &params.config_yaml)
                .await
                .map_err(|e| Status::internal(format!("failed to write staged config: {e}")))?;
            info!(path = staged_path, "apply_config staged: config queued for next boot");
            self.event_bus
                .publish_task("apply-config", "staged", "config staged for next boot");
            let diffs = ironkata_common::machine_config::diff(&current_config, &proposed_config);
            let diff_summary = format_diff_summary(&diffs);
            // Update generation even for staged.
            let _ = std::fs::write(&gen_path, new_gen.to_string());
            return Ok(Response::new(ApplyConfigResponse {
                accepted: true,
                message: "config staged — will be applied on next boot".to_string(),
                warnings,
                generation: new_gen,
                diff_summary,
            }));
        }

        // REBOOT (0) or NO_REBOOT (1) — write immediately.
        let config_path = "/etc/ironkata/config.yaml";
        tokio::fs::create_dir_all("/etc/ironkata").await.ok();
        tokio::fs::write(config_path, &params.config_yaml)
            .await
            .map_err(|e| Status::internal(format!("failed to write config: {e}")))?;
        info!(mode, "apply_config: config written");

        // Persist new generation counter.
        let _ = std::fs::write(&gen_path, new_gen.to_string());

        if let Some(hostname) = &proposed_config.machine.hostname {
            if let Err(e) = apply_hostname(hostname).await {
                warn!(error = %e, "failed to apply hostname live");
            }
        }

        self.event_bus
            .publish_task("apply-config", "completed", "config applied");

        if mode == 0 {
            let _ = tokio::fs::write("/run/ironkata/reboot-requested", "1").await;
            info!("apply_config: reboot requested");
        }

        let diffs = ironkata_common::machine_config::diff(&current_config, &proposed_config);
        let diff_summary = format_diff_summary(&diffs);

        Ok(Response::new(ApplyConfigResponse {
            accepted: true,
            message: if mode == 0 {
                "config applied — rebooting".to_string()
            } else {
                "config applied (no reboot)".to_string()
            },
            warnings,
            generation: new_gen,
            diff_summary,
        }))
    }

    async fn reboot(
        &self,
        req: Request<RebootRequest>,
    ) -> Result<Response<RebootResponse>, Status> {
        require_role(caller_role(&req), Role::Operator)?;
        let reason = &req.get_ref().reason;
        info!(reason, "reboot requested via API");
        let _ = tokio::fs::write("/run/ironkata/reboot-requested", "1").await;
        self.event_bus
            .publish_status("Rebooting", &format!("reboot requested: {reason}"));
        Ok(Response::new(RebootResponse {}))
    }

    async fn shutdown(
        &self,
        req: Request<ShutdownRequest>,
    ) -> Result<Response<ShutdownResponse>, Status> {
        require_role(caller_role(&req), Role::Operator)?;
        let reason = &req.get_ref().reason;
        info!(reason, "shutdown requested via API");
        let _ = tokio::fs::write("/run/ironkata/shutdown-requested", "1").await;
        self.event_bus
            .publish_status("ShuttingDown", &format!("shutdown requested: {reason}"));
        Ok(Response::new(ShutdownResponse {}))
    }

    type LogsStream = LogsStream;

    async fn logs(&self, req: Request<LogsRequest>) -> Result<Response<Self::LogsStream>, Status> {
        let params = req.into_inner();
        let tail = params.tail.max(1) as usize;
        let service_filter = params.service.clone();
        let follow = params.follow;

        let log_data = tokio::fs::read_to_string("/run/ironkata/api.log")
            .await
            .unwrap_or_default();

        let lines: Vec<String> = log_data
            .lines()
            .rev()
            .take(tail)
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();

        let now_ns = now_ns();

        let stream = async_stream::stream! {
            for line in &lines {
                if !service_filter.is_empty() && !line.contains(&service_filter) {
                    continue;
                }
                let level = parse_log_level(line);
                yield Ok(LogEvent {
                    service: if service_filter.is_empty() {
                        "ironkata-api".into()
                    } else {
                        service_filter.clone()
                    },
                    level,
                    message: line.clone(),
                    timestamp_ns: now_ns,
                });
            }
            if follow {
                // In a full implementation: tail the log file using inotify.
                // Placeholder: just hold the stream open until cancelled.
                let mut interval = tokio::time::interval(Duration::from_secs(60));
                loop {
                    interval.tick().await;
                }
            }
        };

        Ok(Response::new(Box::pin(stream) as Self::LogsStream))
    }

    async fn get_boot_phase(
        &self,
        _req: Request<BootPhaseRequest>,
    ) -> Result<Response<BootPhaseResponse>, Status> {
        let phase = tokio::fs::read_to_string("/run/ironkata/boot-phase")
            .await
            .unwrap_or_else(|_| "Unknown".to_string())
            .trim()
            .to_string();
        Ok(Response::new(BootPhaseResponse { phase }))
    }

    type UpgradeStream = UpgradeStream;

    /// Upgrade the OS image.
    ///
    /// If `staged = true`, write a `StagedUpgrade` record to STATE and return.
    /// ironkata-init will execute the upgrade on next boot before starting services.
    async fn upgrade(
        &self,
        req: Request<UpgradeRequest>,
    ) -> Result<Response<Self::UpgradeStream>, Status> {
        require_role(caller_role(&req), Role::Admin)?;

        let params = req.into_inner();
        info!(image = %params.image, preserve = params.preserve, staged = params.staged, "upgrade requested");

        if params.staged {
            let record = crate::upgrade::StagedUpgrade {
                image: params.image.clone(),
                preserve: params.preserve,
                staged_at: chrono::Utc::now(),
            };
            if let Err(e) = crate::upgrade::write_staged_upgrade(&record) {
                let msg = format!("failed to write staged upgrade: {e}");
                let stream = async_stream::stream! {
                    yield Ok(UpgradeEvent {
                        phase: "Error".into(),
                        progress_pct: 0,
                        message: msg,
                    });
                };
                return Ok(Response::new(Box::pin(stream) as Self::UpgradeStream));
            }
            info!(image = %params.image, "upgrade staged for next boot");
            self.event_bus
                .publish_task("upgrade", "staged", &format!("upgrade staged: {}", params.image));
            let stream = async_stream::stream! {
                yield Ok(UpgradeEvent {
                    phase: "Staged".into(),
                    progress_pct: 100,
                    message: "upgrade staged — will execute on next boot".into(),
                });
            };
            return Ok(Response::new(Box::pin(stream) as Self::UpgradeStream));
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel::<(u32, String)>(16);
        let image = params.image.clone();
        let bus = self.event_bus.clone();

        tokio::spawn(async move {
            let slot = crate::upgrade::Slot::B;
            if let Err(e) = crate::upgrade::perform_upgrade(&image, slot, tx.clone()).await {
                let _ = tx.send((0, format!("Error: {e}"))).await;
            }
            bus.publish_task("upgrade", "completed", &format!("upgrade finished: {image}"));
        });

        let stream = async_stream::stream! {
            while let Some((pct, msg)) = rx.recv().await {
                let phase = if pct < 100 { "Upgrading" } else { "Done" };
                yield Ok(UpgradeEvent {
                    phase: phase.into(),
                    progress_pct: pct,
                    message: msg,
                });
            }
        };

        Ok(Response::new(Box::pin(stream) as Self::UpgradeStream))
    }

    async fn enter_maintenance(
        &self,
        req: Request<MaintenanceRequest>,
    ) -> Result<Response<MaintenanceResponse>, Status> {
        require_role(caller_role(&req), Role::Operator)?;
        let reason = req.into_inner().reason;
        info!(reason, "entering maintenance mode");
        self.maintenance.store(true, Ordering::Relaxed);
        let _ = std::fs::create_dir_all("/run/ironkata");
        let _ = std::fs::write("/run/ironkata/maintenance", "1");
        let _ = std::fs::write("/run/ironkata/boot-phase", "Maintenance");
        self.event_bus.publish_phase("Maintenance", "entered");
        Ok(Response::new(MaintenanceResponse {
            active: true,
            message: format!("maintenance mode enabled: {reason}"),
        }))
    }

    async fn exit_maintenance(
        &self,
        req: Request<MaintenanceRequest>,
    ) -> Result<Response<MaintenanceResponse>, Status> {
        require_role(caller_role(&req), Role::Operator)?;
        info!("exiting maintenance mode");
        self.maintenance.store(false, Ordering::Relaxed);
        let _ = std::fs::remove_file("/run/ironkata/maintenance");
        let _ = std::fs::write("/run/ironkata/boot-phase", "Running");
        self.event_bus.publish_phase("Maintenance", "exited");
        Ok(Response::new(MaintenanceResponse {
            active: false,
            message: "maintenance mode disabled".to_string(),
        }))
    }

    async fn get_maintenance_status(
        &self,
        _req: Request<MaintenanceStatusRequest>,
    ) -> Result<Response<MaintenanceStatusResponse>, Status> {
        let active = self.maintenance.load(Ordering::Relaxed);
        let reason = if active {
            tokio::fs::read_to_string("/run/ironkata/boot-phase")
                .await
                .unwrap_or_else(|_| "active".to_string())
        } else {
            String::new()
        };
        Ok(Response::new(MaintenanceStatusResponse { active, reason }))
    }

    type StatsStream = StatsStream;

    async fn stats(
        &self,
        req: Request<StatsRequest>,
    ) -> Result<Response<Self::StatsStream>, Status> {
        let interval_ms = req.into_inner().interval_ms.max(500);

        let stream = async_stream::stream! {
            let mut interval = tokio::time::interval(Duration::from_millis(interval_ms as u64));
            loop {
                interval.tick().await;

                let uptime = read_uptime_secs().await;
                let (total_gib, used_gib) = read_memory_gib().await;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as u64;

                yield Ok(StatsEvent {
                    cpu_usage_pct: 0.0,
                    ram_used_gib: used_gib,
                    ram_total_gib: total_gib,
                    uptime_secs: uptime,
                    process_count: count_processes().await,
                    timestamp_ns: now,
                });
            }
        };

        Ok(Response::new(Box::pin(stream) as Self::StatsStream))
    }

    // ── Events ────────────────────────────────────────────────────────────────

    type EventsStream = EventsStream;

    async fn events(
        &self,
        req: Request<EventsRequest>,
    ) -> Result<Response<Self::EventsStream>, Status> {
        let follow = req.into_inner().follow;
        let (snapshot, mut rx) = self.event_bus.subscribe();

        let stream = async_stream::stream! {
            for event in snapshot {
                yield Ok(event);
            }

            if !follow {
                return;
            }

            loop {
                match rx.recv().await {
                    Ok(event) => yield Ok(event),
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        yield Ok(MachineEvent {
                            event: Some(machine_event::Event::MachineStatusEvent(
                                MachineStatusEvent {
                                    status: "EventsLagged".into(),
                                    message: format!("skipped {n} events"),
                                    timestamp_ns: now_ns(),
                                },
                            )),
                        });
                    }
                }
            }
        };

        Ok(Response::new(Box::pin(stream) as Self::EventsStream))
    }

    // ── CA Rotation ───────────────────────────────────────────────────────────

    type RotateCAStream = RotateCAStream;

    async fn rotate_ca(
        &self,
        req: Request<RotateCaRequest>,
    ) -> Result<Response<Self::RotateCAStream>, Status> {
        require_role(caller_role(&req), Role::Admin)?;

        let params = req.into_inner();
        let accepted_cas = self.accepted_cas.clone();
        let bus = self.event_bus.clone();

        let (tx, mut rx) = tokio::sync::mpsc::channel::<RotateCaEvent>(16);

        tokio::spawn(async move {
            let tx2 = tx.clone();
            let progress: crate::ca_rotation::ProgressFn = Box::new(move |phase, message, error| {
                let _ = tx2.try_send(RotateCaEvent {
                    phase: phase.to_string(),
                    message: message.to_string(),
                    error,
                });
            });

            if let Err(e) = crate::ca_rotation::rotate_ca(
                params.new_ca_pem,
                params.new_ca_key_pem,
                accepted_cas,
                progress,
            )
            .await
            {
                let _ = tx.try_send(RotateCaEvent {
                    phase: "Error".into(),
                    message: e.clone(),
                    error: true,
                });
                bus.publish_status("CARotationFailed", &e);
            } else {
                bus.publish_status("CARotationDone", "CA rotation complete");
            }
        });

        let stream = async_stream::stream! {
            while let Some(event) = rx.recv().await {
                let done = event.phase == "Done" || event.error;
                yield Ok(event);
                if done { break; }
            }
        };

        Ok(Response::new(Box::pin(stream) as Self::RotateCAStream))
    }

    // ── IssueCertificate ──────────────────────────────────────────────────

    async fn issue_certificate(
        &self,
        req: Request<IssueCertificateRequest>,
    ) -> Result<Response<IssueCertificateResponse>, Status> {
        let params = req.into_inner();

        let client_id = params.client_id.trim().to_string();
        if client_id.is_empty() {
            return Err(Status::invalid_argument("client_id must not be empty"));
        }

        let role = match params.role.as_str() {
            "os:admin" | "os:operator" | "os:reader" => params.role.clone(),
            other => return Err(Status::invalid_argument(format!(
                "invalid role '{other}': must be os:admin, os:operator, or os:reader"
            ))),
        };

        let validity_days = if params.validity_days == 0 { 365 } else { params.validity_days };

        let ca_cert_path = self.pki_dir.join("ca.crt");
        let ca_key_path = self.pki_dir.join("ca.key");

        let ca_cert_pem = tokio::fs::read_to_string(&ca_cert_path).await.map_err(|e| {
            Status::unavailable(format!("CA cert not found at {}: {e}", ca_cert_path.display()))
        })?;
        let ca_key_pem = tokio::fs::read_to_string(&ca_key_path).await.map_err(|e| {
            Status::unavailable(format!("CA key not found at {}: {e}", ca_key_path.display()))
        })?;

        let (client_cert_pem, client_key_pem) =
            issue_client_cert(&ca_key_pem, &ca_cert_pem, &client_id, &role, validity_days)
                .map_err(|e| Status::internal(format!("cert issuance failed: {e}")))?;

        info!(client_id, role, validity_days, "issued client certificate");

        Ok(Response::new(IssueCertificateResponse {
            client_cert_pem,
            client_key_pem,
            ca_cert_pem,
            client_id,
            role,
        }))
    }

    // ── GetPlatformInfo ──────────────────────────────────────────────────

    async fn get_platform_info(
        &self,
        _req: Request<PlatformInfoRequest>,
    ) -> Result<Response<PlatformInfoResponse>, Status> {
        let platform = ironkata_platform::detect();
        let info = platform
            .platform_info()
            .await
            .map_err(|e| Status::internal(format!("platform info: {e}")))?;

        Ok(Response::new(PlatformInfoResponse {
            platform: info.platform,
            hostname: info.hostname,
            instance_id: info.instance_id.unwrap_or_default(),
            region: info.region.unwrap_or_default(),
            zone: info.zone.unwrap_or_default(),
            instance_type: info.instance_type.unwrap_or_default(),
            userdata: info.userdata.unwrap_or_default(),
            labels: info.labels,
        }))
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

fn read_kernel_version() -> String {
    std::fs::read_to_string("/proc/version")
        .ok()
        .and_then(|s| s.split_whitespace().nth(2).map(String::from))
        .unwrap_or_default()
}

fn hostname_or_unknown() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into())
}

async fn apply_hostname(hostname: &str) -> std::io::Result<()> {
    tokio::fs::write("/proc/sys/kernel/hostname", hostname).await
}

async fn read_uptime_secs() -> u64 {
    tokio::fs::read_to_string("/proc/uptime")
        .await
        .ok()
        .and_then(|s| {
            s.split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
        })
        .map(|f| f as u64)
        .unwrap_or(0)
}

async fn read_memory_gib() -> (f64, f64) {
    let content = tokio::fs::read_to_string("/proc/meminfo")
        .await
        .unwrap_or_default();
    let mut total_kb: u64 = 0;
    let mut available_kb: u64 = 0;

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = parse_kb(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            available_kb = parse_kb(rest);
        }
    }

    let total = total_kb as f64 / (1024.0 * 1024.0);
    let used = (total_kb.saturating_sub(available_kb)) as f64 / (1024.0 * 1024.0);
    (total, used)
}

fn parse_kb(s: &str) -> u64 {
    s.trim().trim_end_matches("kB").trim().parse().unwrap_or(0)
}

async fn count_processes() -> u32 {
    let mut count: u32 = 0;
    let mut entries = match tokio::fs::read_dir("/proc").await {
        Ok(e) => e,
        Err(_) => return 0,
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry
            .file_name()
            .to_string_lossy()
            .chars()
            .all(|c| c.is_ascii_digit())
        {
            count += 1;
        }
    }
    count
}

fn parse_log_level(line: &str) -> i32 {
    let l = line.to_ascii_uppercase();
    if l.contains("ERROR") {
        4
    } else if l.contains("WARN") {
        3
    } else if l.contains("DEBUG") {
        1
    } else {
        2
    }
}

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

/// Format a list of config diffs as a compact human-readable summary string.
fn format_diff_summary(diffs: &[ironkata_common::machine_config::ConfigDiff]) -> String {
    if diffs.is_empty() {
        return String::new();
    }
    diffs
        .iter()
        .map(|d| format!("  {} : {} → {}", d.path, d.from, d.to))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Generate an Ed25519 client certificate signed by the node CA.
///
/// Returns (client_cert_pem, client_key_pem).
fn issue_client_cert(
    ca_key_pem: &str,
    ca_cert_pem: &str,
    client_id: &str,
    role: &str,
    validity_days: u32,
) -> Result<(String, String), String> {
    // Load CA key pair and reconstruct the CA certificate for signing.
    let ca_key = KeyPair::from_pem(ca_key_pem).map_err(|e| format!("parse CA key: {e}"))?;

    let ca_params = CertificateParams::from_ca_cert_pem(ca_cert_pem)
        .map_err(|e| format!("parse CA cert: {e}"))?;
    let ca_cert = ca_params
        .self_signed(&ca_key)
        .map_err(|e| format!("reconstruct CA cert: {e}"))?;

    // Build client certificate parameters.
    let client_key =
        KeyPair::generate_for(&rcgen::PKCS_ED25519).map_err(|e| format!("gen client key: {e}"))?;

    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, client_id);
    dn.push(DnType::OrganizationName, role);

    let now = OffsetDateTime::now_utc();
    let not_after = now + time::Duration::days(validity_days as i64);

    let mut params = CertificateParams::default();
    params.distinguished_name = dn;
    params.is_ca = IsCa::NoCa;
    params.not_before = now;
    params.not_after = not_after;
    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
    ];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];

    let client_cert = params
        .signed_by(&client_key, &ca_cert, &ca_key)
        .map_err(|e| format!("sign client cert: {e}"))?;

    Ok((client_cert.pem(), client_key.serialize_pem()))
}
