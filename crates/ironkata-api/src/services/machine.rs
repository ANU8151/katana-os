use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio_stream::Stream;
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use ironkata_controller::{ResourceKey, ResourceStore};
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
// Stream type aliases for diagnostics — defined after proto is extended.
type DmesgStream = Pin<Box<dyn Stream<Item = Result<DmesgEvent, Status>> + Send>>;
type DiskUsageStream = Pin<Box<dyn Stream<Item = Result<DiskUsageEntry, Status>> + Send>>;
#[allow(dead_code)]
type ServiceListStream = Pin<Box<dyn Stream<Item = Result<ServiceEntry, Status>> + Send>>;

use rcgen::{CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, KeyUsagePurpose};
use time::OffsetDateTime;

pub struct MachineServiceImpl {
    pub maintenance: Arc<AtomicBool>,
    pub event_bus: Arc<EventBus>,
    pub accepted_cas: AcceptedCAs,
    pub pki_dir: PathBuf,
    pub data_root: PathBuf,
    /// Shared resource store — used to push `MachineConfig` on `apply_config`
    /// so that platform controllers react without a reboot.
    pub resource_store: Arc<ResourceStore>,
}

impl MachineServiceImpl {
    pub fn new(event_bus: Arc<EventBus>, pki_dir: PathBuf, resource_store: Arc<ResourceStore>) -> Self {
        let active = std::path::Path::new("/run/ironkata/maintenance").exists();
        if active {
            warn!("maintenance mode active (detected /run/ironkata/maintenance)");
        }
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
            resource_store,
        }
    }
}

impl Default for MachineServiceImpl {
    fn default() -> Self {
        Self::new(
            Arc::new(EventBus::new()),
            PathBuf::from("/var/lib/ironkata/pki"),
            Arc::new(ResourceStore::new()),
        )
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

        // Push MachineSpec into the resource store so platform controllers
        // (hostname, DNS, address, firewall) reconcile live without a reboot.
        if let Ok(spec_json) = serde_json::to_value(&proposed_config.machine) {
            self.resource_store
                .put(ResourceKey::global("MachineConfig", "current"), "Ready", spec_json)
                .await;
            info!("apply_config: MachineConfig pushed to resource store");
        }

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

        // If service is specified, read from /run/ironkata/<service>.log;
        // otherwise read from ironkata-api's own log.
        let log_path = if service_filter.is_empty() {
            "/run/ironkata/ironkata-api.log".to_string()
        } else {
            format!("/run/ironkata/{}.log", service_filter)
        };

        let service_name = if service_filter.is_empty() {
            "ironkata-api".to_string()
        } else {
            service_filter.clone()
        };

        let log_data = tokio::fs::read_to_string(&log_path)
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
                let level = parse_log_level(line);
                yield Ok(LogEvent {
                    service: service_name.clone(),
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

    // ── Factory reset ─────────────────────────────────────────────────────────

    async fn reset(
        &self,
        req: Request<ResetRequest>,
    ) -> Result<Response<ResetResponse>, Status> {
        require_role(caller_role(&req), Role::Admin)?;
        let reason = req.get_ref().reason.clone();
        let wipe_data = req.get_ref().wipe_data;
        info!(reason, wipe_data, "factory reset requested via API");

        // Write a reset marker that ironkata-init reads on shutdown.
        tokio::fs::create_dir_all("/run/ironkata").await.ok();
        let payload = serde_json::json!({"wipe_data": wipe_data, "reason": reason}).to_string();
        tokio::fs::write("/run/ironkata/reset-requested", payload)
            .await
            .map_err(|e| Status::internal(format!("failed to write reset marker: {e}")))?;

        self.event_bus
            .publish_status("Resetting", &format!("factory reset: {reason}"));

        // Trigger a reboot so ironkata-init performs the wipe during shutdown.
        let _ = tokio::fs::write("/run/ironkata/reboot-requested", "1").await;

        Ok(Response::new(ResetResponse {
            message: format!("reset initiated — rebooting (wipe_data={wipe_data})"),
        }))
    }

    // ── Diagnostics: dmesg ────────────────────────────────────────────────────

    type DmesgStream = DmesgStream;

    async fn dmesg(
        &self,
        req: Request<DmesgRequest>,
    ) -> Result<Response<Self::DmesgStream>, Status> {
        let tail = req.get_ref().tail;
        let follow = req.get_ref().follow;

        // Read /dev/kmsg with O_NONBLOCK so it returns immediately when the
        // ring buffer is exhausted rather than blocking forever.
        let kmsg_lines = tokio::task::spawn_blocking(|| {
            use std::io::Read;
            use std::os::unix::fs::OpenOptionsExt;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(nix::libc::O_NONBLOCK)
                .open("/dev/kmsg");
            let mut file = match file {
                Ok(f) => f,
                Err(_) => return Vec::new(),
            };
            let mut buf = Vec::with_capacity(256 * 1024);
            let mut tmp = [0u8; 4096];
            loop {
                match file.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    Err(_) => break, // EAGAIN or permission error
                }
            }
            String::from_utf8_lossy(&buf)
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();

        let stream = async_stream::stream! {
            let start = if tail > 0 {
                kmsg_lines.len().saturating_sub(tail as usize)
            } else {
                0
            };

            for line in &kmsg_lines[start..] {
                // kmsg format: "<priority>,<seq>,<timestamp_us>,<flags>;<message>"
                if let Some((_meta, message)) = line.split_once(';') {
                    let parts: Vec<&str> = line.splitn(4, ',').collect();
                    let priority = parts.first().and_then(|p| p.parse::<u32>().ok()).unwrap_or(6);
                    let ts_us = parts.get(2).and_then(|t| t.parse::<u64>().ok()).unwrap_or(0);
                    yield Ok(DmesgEvent {
                        message: message.to_string(),
                        timestamp_ns: ts_us * 1000,
                        priority,
                    });
                }
            }

            if follow {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
                loop {
                    interval.tick().await;
                    // Re-read new messages (O_NONBLOCK, seek to end not supported on kmsg).
                    if let Ok(handle) = tokio::task::spawn_blocking(|| {
                        use std::io::Read;
                        use std::os::unix::fs::OpenOptionsExt;
                        let file = std::fs::OpenOptions::new()
                            .read(true)
                            .custom_flags(nix::libc::O_NONBLOCK)
                            .open("/dev/kmsg");
                        let mut file = file.ok()?;
                        let mut tmp = [0u8; 4096];
                        let mut lines = Vec::new();
                        loop {
                            match file.read(&mut tmp) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    for l in String::from_utf8_lossy(&tmp[..n]).lines() {
                                        lines.push(l.to_owned());
                                    }
                                }
                            }
                        }
                        Some(lines)
                    }).await {
                        for line in handle.into_iter().flatten() {
                            if let Some((_meta, message)) = line.split_once(';') {
                                let parts: Vec<&str> = line.splitn(4, ',').collect();
                                let priority = parts.first().and_then(|p| p.parse::<u32>().ok()).unwrap_or(6);
                                let ts_us = parts.get(2).and_then(|t| t.parse::<u64>().ok()).unwrap_or(0);
                                yield Ok(DmesgEvent {
                                    message: message.to_string(),
                                    timestamp_ns: ts_us * 1000,
                                    priority,
                                });
                            }
                        }
                    }
                }
            }
        };

        Ok(Response::new(Box::pin(stream)))
    }

    // ── Diagnostics: mounts ───────────────────────────────────────────────────

    async fn mounts(
        &self,
        _req: Request<MountsRequest>,
    ) -> Result<Response<MountsResponse>, Status> {
        let content = tokio::fs::read_to_string("/proc/mounts")
            .await
            .map_err(|e| Status::internal(format!("read /proc/mounts: {e}")))?;

        let mut mounts = Vec::new();
        for line in content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 4 {
                continue;
            }
            let (device, mount_point, fs_type, options) =
                (parts[0], parts[1], parts[2], parts[3]);

            // Get disk usage via statvfs.
            let (total_bytes, used_bytes, avail_bytes) =
                statvfs_usage(mount_point).unwrap_or((0, 0, 0));

            mounts.push(MountEntry {
                device: device.to_string(),
                mount_point: mount_point.to_string(),
                fs_type: fs_type.to_string(),
                options: options.to_string(),
                total_bytes,
                used_bytes,
                avail_bytes,
            });
        }

        Ok(Response::new(MountsResponse { mounts }))
    }

    // ── Diagnostics: disk usage ───────────────────────────────────────────────

    type DiskUsageStream = DiskUsageStream;

    async fn disk_usage(
        &self,
        req: Request<DiskUsageRequest>,
    ) -> Result<Response<Self::DiskUsageStream>, Status> {
        let paths = if req.get_ref().paths.is_empty() {
            vec![
                "/".to_string(),
                "/var/lib/ironkata".to_string(),
                "/run".to_string(),
                "/tmp".to_string(),
            ]
        } else {
            req.get_ref().paths.clone()
        };

        let stream = async_stream::stream! {
            for path in paths {
                match statvfs_usage(&path) {
                    Some((total_bytes, used_bytes, avail_bytes)) => {
                        let use_pct = if total_bytes > 0 {
                            (used_bytes as f32 / total_bytes as f32) * 100.0
                        } else {
                            0.0
                        };
                        yield Ok(DiskUsageEntry { path, total_bytes, used_bytes, avail_bytes, use_pct });
                    }
                    None => {
                        // Path doesn't exist or not mounted — skip silently.
                    }
                }
            }
        };

        Ok(Response::new(Box::pin(stream)))
    }

    // ── Diagnostics: network stats ────────────────────────────────────────────

    async fn network_stats(
        &self,
        _req: Request<NetworkStatsRequest>,
    ) -> Result<Response<NetworkStatsResponse>, Status> {
        let content = tokio::fs::read_to_string("/proc/net/dev")
            .await
            .map_err(|e| Status::internal(format!("read /proc/net/dev: {e}")))?;

        let mut interfaces = Vec::new();
        // Skip the first two header lines.
        for line in content.lines().skip(2) {
            let line = line.trim();
            let Some((name_raw, stats_raw)) = line.split_once(':') else { continue };
            let name = name_raw.trim().to_string();
            let nums: Vec<u64> = stats_raw
                .split_whitespace()
                .filter_map(|s| s.parse().ok())
                .collect();
            if nums.len() < 16 {
                continue;
            }
            interfaces.push(InterfaceStats {
                name,
                rx_bytes: nums[0],
                rx_packets: nums[1],
                rx_errors: nums[2],
                rx_dropped: nums[3],
                tx_bytes: nums[8],
                tx_packets: nums[9],
                tx_errors: nums[10],
                tx_dropped: nums[11],
            });
        }

        Ok(Response::new(NetworkStatsResponse { interfaces }))
    }

    // ── Service lifecycle ─────────────────────────────────────────────────────

    async fn service_list(
        &self,
        _req: Request<ServiceListRequest>,
    ) -> Result<Response<ServiceListResponse>, Status> {
        let json = init_ctl_send("list", None).await?;
        let values: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap_or_default();
        let entries = values.into_iter().map(|v| ServiceEntry {
            name: v["name"].as_str().unwrap_or("").to_string(),
            state: v["state"].as_str().unwrap_or("unknown").to_string(),
            pid: v["pid"].as_u64().unwrap_or(0) as u32,
            restart_count: v["restart_count"].as_u64().unwrap_or(0) as u32,
            health: v["health"].as_str().unwrap_or("unknown").to_string(),
        }).collect();
        Ok(Response::new(ServiceListResponse { services: entries }))
    }

    async fn service_start(
        &self,
        req: Request<ServiceStartRequest>,
    ) -> Result<Response<ServiceStartResponse>, Status> {
        require_role(caller_role(&req), Role::Operator)?;
        let name = req.into_inner().service;
        let resp = init_ctl_send("start", Some(&name)).await?;
        Ok(Response::new(ServiceStartResponse { ok: true, message: resp }))
    }

    async fn service_stop(
        &self,
        req: Request<ServiceStopRequest>,
    ) -> Result<Response<ServiceStopResponse>, Status> {
        require_role(caller_role(&req), Role::Operator)?;
        let name = req.into_inner().service;
        let resp = init_ctl_send("stop", Some(&name)).await?;
        Ok(Response::new(ServiceStopResponse { ok: true, message: resp }))
    }

    async fn service_restart(
        &self,
        req: Request<ServiceRestartRequest>,
    ) -> Result<Response<ServiceRestartResponse>, Status> {
        require_role(caller_role(&req), Role::Operator)?;
        let name = req.into_inner().service;
        let resp = init_ctl_send("restart", Some(&name)).await?;
        Ok(Response::new(ServiceRestartResponse { ok: true, message: resp }))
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

/// Get (total_bytes, used_bytes, avail_bytes) for a path via statvfs.
fn statvfs_usage(path: &str) -> Option<(u64, u64, u64)> {
    use nix::sys::statvfs::statvfs;
    let stat = statvfs(path).ok()?;
    let block_size = stat.block_size() as u64;
    let total = stat.blocks() * block_size;
    let avail = stat.blocks_available() * block_size;
    let used = total.saturating_sub(stat.blocks_free() * block_size);
    Some((total, used, avail))
}

/// Send a command to the ironkata-init control socket at /run/ironkata/init.sock.
/// Returns the response string on success.
async fn init_ctl_send(cmd: &str, service: Option<&str>) -> Result<String, Status> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    let mut stream = UnixStream::connect("/run/ironkata/init.sock")
        .await
        .map_err(|e| Status::unavailable(format!("init control socket unavailable: {e}")))?;

    let req = match service {
        Some(name) => format!("{cmd} {name}\n"),
        None => format!("{cmd}\n"),
    };

    stream.write_all(req.as_bytes()).await
        .map_err(|e| Status::internal(format!("init ctl write: {e}")))?;

    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await
        .map_err(|e| Status::internal(format!("init ctl read: {e}")))?;

    String::from_utf8(buf)
        .map_err(|_| Status::internal("init ctl: non-UTF8 response"))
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
