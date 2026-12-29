use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio_stream::{wrappers::IntervalStream, Stream, StreamExt};
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use katana_common::boot_meta::{normalize_slot, BootMetaPartition};
use katana_controller::{ResourceKey, ResourceStore};
use katana_proto::machine::machine_service_server::MachineService;
use katana_proto::machine::*;

use crate::ca_rotation::AcceptedCAs;
use crate::events::EventBus;
use crate::fanout::FanOutPool;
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

/// Two-sample CPU utilisation snapshot from `/proc/stat`.
#[derive(Clone)]
struct CpuSnapshot {
    user: u64,
    nice: u64,
    system: u64,
    idle: u64,
    iowait: u64,
    irq: u64,
    softirq: u64,
    steal: u64,
}

impl CpuSnapshot {
    fn total(&self) -> u64 {
        self.user
            + self.nice
            + self.system
            + self.idle
            + self.iowait
            + self.irq
            + self.softirq
            + self.steal
    }

    fn busy(&self) -> u64 {
        self.total() - self.idle - self.iowait
    }
}

fn read_proc_stat_cpu() -> Option<CpuSnapshot> {
    let content = std::fs::read_to_string("/proc/stat").ok()?;
    let line = content.lines().next()?;
    // "cpu  user nice system idle iowait irq softirq steal ..."
    let mut parts = line.split_whitespace();
    parts.next(); // skip "cpu"
    let mut vals = [0u64; 8];
    for v in &mut vals {
        *v = parts.next()?.parse().ok()?;
    }
    Some(CpuSnapshot {
        user: vals[0],
        nice: vals[1],
        system: vals[2],
        idle: vals[3],
        iowait: vals[4],
        irq: vals[5],
        softirq: vals[6],
        steal: vals[7],
    })
}

pub struct MachineServiceImpl {
    pub maintenance: Arc<AtomicBool>,
    pub event_bus: Arc<EventBus>,
    pub accepted_cas: AcceptedCAs,
    pub pki_dir: PathBuf,
    pub data_root: PathBuf,
    /// Shared resource store — used to push `MachineConfig` on `apply_config`
    /// so that platform controllers react without a reboot.
    pub resource_store: Arc<ResourceStore>,
    /// Fan-out connection pool for `x-katana-nodes` header support.
    pub fanout_pool: FanOutPool,
}

impl MachineServiceImpl {
    pub fn new(
        event_bus: Arc<EventBus>,
        pki_dir: PathBuf,
        resource_store: Arc<ResourceStore>,
        fanout_pool: FanOutPool,
    ) -> Self {
        let active = std::path::Path::new("/run/katana/maintenance").exists();
        if active {
            warn!("maintenance mode active (detected /run/katana/maintenance)");
        }
        let data_root = pki_dir
            .parent()
            .unwrap_or(std::path::Path::new("/var/lib/katana"))
            .to_path_buf();
        Self {
            maintenance: Arc::new(AtomicBool::new(active)),
            event_bus,
            accepted_cas: AcceptedCAs::load_from_disk(),
            pki_dir,
            data_root,
            resource_store,
            fanout_pool,
        }
    }
}

impl Default for MachineServiceImpl {
    fn default() -> Self {
        Self::new(
            Arc::new(EventBus::new()),
            PathBuf::from("/var/lib/katana/pki"),
            Arc::new(ResourceStore::new()),
            FanOutPool::new(),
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
        req: Request<VersionRequest>,
    ) -> Result<Response<VersionResponse>, Status> {
        let nodes = crate::fanout::parse_nodes_header(req.metadata());
        if !nodes.is_empty() {
            // Fan out to listed nodes; embed results as newline-separated version strings.
            let results = crate::fanout::fan_out_version(&nodes, &self.fanout_pool).await;
            let version_lines: Vec<String> = results
                .iter()
                .map(|(node, r)| format!("{node}: {} ({})", r.version, r.build_hash))
                .collect();
            return Ok(Response::new(VersionResponse {
                version: version_lines.join("\n"),
                build_hash: results
                    .iter()
                    .map(|(_, r)| r.build_hash.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
                kernel_version: String::new(),
                arch: String::new(),
                git_sha: results
                    .iter()
                    .map(|(_, r)| r.git_sha.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
                build_date: results
                    .iter()
                    .map(|(_, r)| r.build_date.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
            }));
        }
        let git_sha = option_env!("KATANA_GIT_SHA").unwrap_or("dev");
        Ok(Response::new(VersionResponse {
            version: env!("CARGO_PKG_VERSION").into(),
            build_hash: git_sha.into(),
            git_sha: git_sha.into(),
            build_date: option_env!("KATANA_BUILD_DATE").unwrap_or("").into(),
            kernel_version: read_kernel_version(),
            arch: std::env::consts::ARCH.into(),
        }))
    }

    async fn get_config(
        &self,
        _req: Request<GetConfigRequest>,
    ) -> Result<Response<GetConfigResponse>, Status> {
        let hostname = hostname_or_unknown();
        let config_yaml =
            tokio::fs::read_to_string(katana_common::machine_config::MACHINE_CONFIG_PATH)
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
    ///   STAGED   (2) — write to /run/katana/staged-config.yaml, apply at next boot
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
            katana_common::machine_config::parse_machine_config(&params.config_yaml)
                .map_err(|_| Status::invalid_argument("invalid MachineConfig YAML or schema"))?;

        let mut warnings = katana_common::machine_config::validate(&proposed_config)
            .map_err(|_| Status::invalid_argument("MachineConfig validation failed"))?;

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
        let current_config =
            katana_common::machine_config::load_canonical_machine_config_or_default()
                .map(|loaded| loaded.config)
                .unwrap_or_default();

        // DRY_RUN = 3
        if mode == 3 {
            info!("apply_config dry-run: config valid");
            let diffs = katana_common::machine_config::diff(&current_config, &proposed_config);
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
            let staged_path = katana_common::machine_config::STAGED_CONFIG_PATH;
            crate::config::write_private_config(
                std::path::Path::new(staged_path),
                params.config_yaml.as_bytes(),
            )
            .map_err(|_| Status::internal("failed to write staged config"))?;
            info!(
                path = staged_path,
                "apply_config staged: config queued for next boot"
            );
            self.event_bus
                .publish_task("apply-config", "staged", "config staged for next boot");
            let diffs = katana_common::machine_config::diff(&current_config, &proposed_config);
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
        let config_path = katana_common::machine_config::MACHINE_CONFIG_PATH;
        crate::config::write_private_config(
            std::path::Path::new(config_path),
            params.config_yaml.as_bytes(),
        )
        .map_err(|_| Status::internal("failed to write config"))?;
        info!(mode, "apply_config: config written");

        // Persist new generation counter.
        let _ = std::fs::write(&gen_path, new_gen.to_string());

        // Push MachineSpec into the resource store so platform controllers
        // (address, firewall) reconcile live without a reboot.
        if let Ok(spec_json) = serde_json::to_value(&proposed_config.machine) {
            self.resource_store
                .put(
                    ResourceKey::global("MachineConfig", "current"),
                    "Ready",
                    spec_json,
                )
                .await;
            info!("apply_config: MachineConfig pushed to resource store");
        }

        if mode == 1 {
            if let Err(error) = super::network::reconcile_network(
                katana_common::network_control::Request::ApplyConfig,
            )
            .await
            {
                warn!(%error, "katana-network notification failed; periodic reconciliation will retry");
                warnings.push(
                    "Live network update unconfirmed. Check network status after reconciliation."
                        .into(),
                );
            }
        }

        self.event_bus
            .publish_task("apply-config", "completed", "config applied");

        if mode == 0 {
            let _ = init_ctl_send("reboot", None).await;
            info!("apply_config: reboot requested");
        }

        let diffs = katana_common::machine_config::diff(&current_config, &proposed_config);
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
        init_ctl_send("reboot", None).await?;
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
        init_ctl_send("shutdown", None).await?;
        self.event_bus
            .publish_status("ShuttingDown", &format!("shutdown requested: {reason}"));
        Ok(Response::new(ShutdownResponse {}))
    }

    type LogsStream = LogsStream;

    async fn logs(&self, req: Request<LogsRequest>) -> Result<Response<Self::LogsStream>, Status> {
        let params = req.into_inner();
        let tail = if params.tail <= 0 {
            50
        } else {
            params.tail.min(10_000) as usize
        };
        let stream = async_stream::try_stream! {
            let mut logs = super::service_logs::ServiceLogs::default();
            let mut tail = Some(tail);
            loop {
                let service = params.service.clone();
                let (reader, result) = tokio::task::spawn_blocking(move || {
                    let result = logs.read(&katana_common::service_logs::SERVICE_LOG_DIRS, &service, tail);
                    (logs, result)
                }).await.map_err(|error| Status::internal(format!("read service logs: {error}")))?;
                logs = reader;
                for event in result.map_err(|error| Status::internal(format!("read service logs: {error}")))? {
                    yield event;
                }
                if !params.follow {
                    break;
                }
                tail = None;
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    async fn get_boot_phase(
        &self,
        _req: Request<BootPhaseRequest>,
    ) -> Result<Response<BootPhaseResponse>, Status> {
        let mut phase = tokio::fs::read_to_string("/run/katana/boot-phase")
            .await
            .unwrap_or_else(|_| "Unknown".to_string())
            .trim()
            .to_string();
        if phase == "Maintenance"
            && katana_platform::machine_config::install_queued().unwrap_or(false)
        {
            phase = "Installing".into();
        }
        Ok(Response::new(BootPhaseResponse { phase }))
    }

    type UpgradeStream = UpgradeStream;

    /// Upgrade the OS image.
    ///
    /// If `staged = true`, write a `StagedUpgrade` record to STATE and return.
    /// katana-init will execute the upgrade on next boot before starting services.
    async fn upgrade(
        &self,
        req: Request<UpgradeRequest>,
    ) -> Result<Response<Self::UpgradeStream>, Status> {
        require_role(caller_role(&req), Role::Admin)?;

        let params = req.into_inner();
        info!(image = %params.image, preserve = params.preserve, staged = params.staged, "upgrade requested");
        if params.image.trim().is_empty() {
            return Err(Status::failed_precondition(
                "upgrade image must be a non-empty signed installer OCI reference",
            ));
        }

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
            self.event_bus.publish_task(
                "upgrade",
                "staged",
                &format!("upgrade staged: {}", params.image),
            );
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
            if let Err(e) = crate::upgrade::perform_upgrade(&image, tx.clone()).await {
                let _ = tx.send((0, format!("Error: {e}"))).await;
            }
            bus.publish_task(
                "upgrade",
                "completed",
                &format!("upgrade finished: {image}"),
            );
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
        let _ = std::fs::create_dir_all("/run/katana");
        let _ = std::fs::write("/run/katana/maintenance", "1");
        let _ = std::fs::write("/run/katana/boot-phase", "Maintenance");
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
        let _ = std::fs::remove_file("/run/katana/maintenance");
        let _ = std::fs::write("/run/katana/boot-phase", "Running");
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
            tokio::fs::read_to_string("/run/katana/boot-phase")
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
            let mut previous: Option<CpuSnapshot> = None;
            let interval = tokio::time::interval(Duration::from_millis(u64::from(interval_ms)));
            let mut ticks = IntervalStream::new(interval);
            while ticks.next().await.is_some() {
                let uptime = read_uptime_secs().await;
                let (total_gib, used_gib) = read_memory_gib().await;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as u64;

                let cpu_pct = {
                    let cur = read_proc_stat_cpu();
                    let pct = match (&previous, &cur) {
                        (Some(prev), Some(cur)) => {
                            let td = cur.total().saturating_sub(prev.total());
                            let bd = cur.busy().saturating_sub(prev.busy());
                            if td > 0 { (bd as f64 / td as f64) * 100.0 } else { 0.0 }
                        }
                        _ => 0.0,
                    };
                    previous = cur;
                    pct
                };

                yield Ok(StatsEvent {
                    cpu_usage_pct: cpu_pct as f32,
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
            let progress: crate::ca_rotation::ProgressFn =
                Box::new(move |phase, message, error| {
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
            other => {
                return Err(Status::invalid_argument(format!(
                    "invalid role '{other}': must be os:admin, os:operator, or os:reader"
                )))
            }
        };

        let validity_days = if params.validity_days == 0 {
            365
        } else {
            params.validity_days
        };

        let ca_cert_path = self.pki_dir.join("ca.crt");
        let ca_key_path = self.pki_dir.join("ca.key");

        let ca_cert_pem = tokio::fs::read_to_string(&ca_cert_path)
            .await
            .map_err(|e| {
                Status::unavailable(format!(
                    "CA cert not found at {}: {e}",
                    ca_cert_path.display()
                ))
            })?;
        let ca_key_pem = tokio::fs::read_to_string(&ca_key_path).await.map_err(|e| {
            Status::unavailable(format!(
                "CA key not found at {}: {e}",
                ca_key_path.display()
            ))
        })?;

        let (client_cert_pem, client_key_pem) = crate::certs::issue_client_cert(
            &ca_key_pem,
            &ca_cert_pem,
            &client_id,
            &role,
            validity_days,
        )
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
        let info = match std::fs::read_to_string("/run/katana/platform-info.json") {
            Ok(json) => serde_json::from_str::<katana_platform::PlatformInfo>(&json)
                .map_err(|e| Status::internal(format!("platform info cache: {e}")))?,
            Err(_) => {
                let platform = katana_platform::detect();
                platform
                    .platform_info()
                    .await
                    .map_err(|e| Status::internal(format!("platform info: {e}")))?
            }
        };

        Ok(Response::new(PlatformInfoResponse {
            platform: info.platform,
            hostname: info.hostname,
            kvm_available: info.kvm_available,
            instance_id: info.instance_id.unwrap_or_default(),
            region: info.region.unwrap_or_default(),
            zone: info.zone.unwrap_or_default(),
            instance_type: info.instance_type.unwrap_or_default(),
            userdata: info.userdata.unwrap_or_default(),
            labels: info.labels,
        }))
    }

    // ── Factory reset ─────────────────────────────────────────────────────────

    async fn reset(&self, req: Request<ResetRequest>) -> Result<Response<ResetResponse>, Status> {
        require_role(caller_role(&req), Role::Admin)?;
        let reason = req.get_ref().reason.clone();
        let wipe_data = req.get_ref().wipe_data;
        info!(reason, wipe_data, "factory reset requested via API");

        // Write a reset marker that katana-init reads on shutdown.
        tokio::fs::create_dir_all("/run/katana").await.ok();
        let payload = serde_json::json!({"wipe_data": wipe_data, "reason": reason}).to_string();
        tokio::fs::write("/run/katana/reset-requested", payload)
            .await
            .map_err(|e| Status::internal(format!("failed to write reset marker: {e}")))?;

        self.event_bus
            .publish_status("Resetting", &format!("factory reset: {reason}"));

        // Trigger a reboot so katana-machine performs the wipe during shutdown.
        let _ = init_ctl_send("reboot", None).await;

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
            let (device, mount_point, fs_type, options) = (parts[0], parts[1], parts[2], parts[3]);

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
                "/var/lib/katana".to_string(),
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
            let Some((name_raw, stats_raw)) = line.split_once(':') else {
                continue;
            };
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
        req: Request<ServiceListRequest>,
    ) -> Result<Response<ServiceListResponse>, Status> {
        let nodes = crate::fanout::parse_nodes_header(req.metadata());
        if !nodes.is_empty() {
            let merged = crate::fanout::fan_out_service_list(&nodes, &self.fanout_pool).await;
            return Ok(Response::new(merged));
        }
        let json = init_ctl_send("list", None).await?;
        let values: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap_or_default();
        let entries = values
            .into_iter()
            .map(|v| ServiceEntry {
                name: v["name"].as_str().unwrap_or("").to_string(),
                state: v["state"].as_str().unwrap_or("unknown").to_string(),
                pid: v["pid"].as_u64().unwrap_or(0) as u32,
                restart_count: v["restart_count"].as_u64().unwrap_or(0) as u32,
                health: v["health"].as_str().unwrap_or("unknown").to_string(),
            })
            .collect();
        Ok(Response::new(ServiceListResponse { services: entries }))
    }

    async fn service_start(
        &self,
        req: Request<ServiceStartRequest>,
    ) -> Result<Response<ServiceStartResponse>, Status> {
        require_role(caller_role(&req), Role::Operator)?;
        let name = req.into_inner().service;
        let resp = init_ctl_send("start", Some(&name)).await?;
        Ok(Response::new(ServiceStartResponse {
            ok: true,
            message: resp,
            runtime_only: true,
            persistence_note: service_lifecycle_persistence_note().to_string(),
        }))
    }

    async fn service_stop(
        &self,
        req: Request<ServiceStopRequest>,
    ) -> Result<Response<ServiceStopResponse>, Status> {
        require_role(caller_role(&req), Role::Operator)?;
        let name = req.into_inner().service;
        let resp = init_ctl_send("stop", Some(&name)).await?;
        Ok(Response::new(ServiceStopResponse {
            ok: true,
            message: resp,
            runtime_only: true,
            persistence_note: service_lifecycle_persistence_note().to_string(),
        }))
    }

    async fn service_restart(
        &self,
        req: Request<ServiceRestartRequest>,
    ) -> Result<Response<ServiceRestartResponse>, Status> {
        require_role(caller_role(&req), Role::Operator)?;
        let name = req.into_inner().service;
        let resp = init_ctl_send("restart", Some(&name)).await?;
        Ok(Response::new(ServiceRestartResponse {
            ok: true,
            message: resp,
            runtime_only: true,
            persistence_note: service_lifecycle_persistence_note().to_string(),
        }))
    }

    // ── Security state ────────────────────────────────────────────────────────

    async fn get_security_state(
        &self,
        req: Request<SecurityStateRequest>,
    ) -> Result<Response<SecurityStateResponse>, Status> {
        require_role(caller_role(&req), Role::Reader)?;
        let resp = tokio::task::spawn_blocking(read_security_state)
            .await
            .map_err(|e| Status::internal(format!("security state task: {e}")))?;
        Ok(Response::new(resp))
    }

    async fn issue_tpm_quote(
        &self,
        req: Request<TpmQuoteRequest>,
    ) -> Result<Response<TpmQuoteResponse>, Status> {
        require_role(caller_role(&req), Role::Reader)?;
        let request = req.into_inner();
        let resp = tokio::task::spawn_blocking(move || issue_tpm_quote_blocking(request))
            .await
            .map_err(|e| Status::internal(format!("TPM quote task: {e}")))?
            .map_err(|error| *error)?;
        Ok(Response::new(resp))
    }

    // ── Diagnostics framework ─────────────────────────────────────────────────

    async fn get_diagnostics(
        &self,
        req: Request<DiagnosticsRequest>,
    ) -> Result<Response<DiagnosticsResponse>, Status> {
        require_role(caller_role(&req), Role::Reader)?;
        let nodes = crate::fanout::parse_nodes_header(req.metadata());
        if !nodes.is_empty() {
            let merged = crate::fanout::fan_out_diagnostics(&nodes, &self.fanout_pool).await;
            return Ok(Response::new(merged));
        }
        // Read from hysteresis-filtered snapshot written by diagnostics controller.
        let snapshot = crate::diagnostics::load_snapshot();
        let checks = if snapshot.is_empty() {
            // Controller hasn't run yet — fall back to one-shot check.
            let pki_dir = self.pki_dir.clone();
            tokio::task::spawn_blocking(move || run_diagnostics(&pki_dir))
                .await
                .map_err(|e| Status::internal(format!("diagnostics task: {e}")))?
                .checks
        } else {
            snapshot
                .into_iter()
                .map(|(name, state)| DiagnosticCheck {
                    name,
                    status: match state.status {
                        crate::diagnostics::CheckStatus::Ok => 0,
                        crate::diagnostics::CheckStatus::Warn => 1,
                        crate::diagnostics::CheckStatus::Fail => 2,
                    },
                    message: state.message,
                    last_changed_unix: state.last_changed_unix,
                })
                .collect()
        };
        Ok(Response::new(DiagnosticsResponse { checks }))
    }

    // ── Boot status ───────────────────────────────────────────────────────────

    async fn get_boot_status(
        &self,
        req: Request<BootStatusRequest>,
    ) -> Result<Response<BootStatusResponse>, Status> {
        require_role(caller_role(&req), Role::Reader)?;
        let resp = tokio::task::spawn_blocking(read_boot_status)
            .await
            .map_err(|e| Status::internal(format!("boot status task: {e}")))?;
        Ok(Response::new(resp))
    }

    async fn recover(
        &self,
        req: Request<RecoveryRequest>,
    ) -> Result<Response<RecoveryResponse>, Status> {
        require_role(caller_role(&req), Role::Admin)?;
        let request = req.into_inner();
        let reason = if request.reason.trim().is_empty() {
            "recovery requested via API".to_string()
        } else {
            request.reason.trim().to_string()
        };

        let mut response = match request.action {
            x if x == RecoveryAction::RecoveryForceSlot as i32 => {
                let slot = normalize_slot(&request.slot)
                    .ok_or_else(|| Status::invalid_argument("slot must be 'a' or 'b'"))?;
                let slot_for_task = slot.clone();
                let record = tokio::task::spawn_blocking(move || {
                    let meta = BootMetaPartition::canonical();
                    let mut record = meta.read()?;
                    record.next_slot = slot_for_task;
                    record.boot_attempts = 0;
                    record.sequence = record.sequence.saturating_add(1);
                    meta.write(&record)?;
                    anyhow::Ok(record)
                })
                .await
                .map_err(|e| Status::internal(format!("boot META update task failed: {e}")))?
                .map_err(|e| Status::internal(format!("failed to force boot slot: {e}")))?;
                let boot_meta_json = serde_json::to_string_pretty(&record)
                    .map_err(|e| Status::internal(format!("serialize boot META: {e}")))?;
                info!(slot, reason, "recovery forced next boot slot");
                RecoveryResponse {
                    changed: true,
                    message: format!("next boot slot forced to {slot}"),
                    boot_meta_json,
                }
            }
            x if x == RecoveryAction::RecoveryClearStagedUpgrade as i32 => {
                crate::upgrade::clear_staged_upgrade();
                info!(reason, "recovery cleared staged upgrade");
                RecoveryResponse {
                    changed: true,
                    message: "staged upgrade cleared".into(),
                    boot_meta_json: String::new(),
                }
            }
            x if x == RecoveryAction::RecoveryRequestStateReset as i32 => {
                tokio::fs::create_dir_all("/run/katana").await.ok();
                let payload =
                    serde_json::json!({"wipe_data": true, "reason": reason, "source": "recover"})
                        .to_string();
                tokio::fs::write("/run/katana/reset-requested", payload)
                    .await
                    .map_err(|e| Status::internal(format!("failed to write reset marker: {e}")))?;
                info!(
                    reason,
                    reboot = request.reboot,
                    "recovery requested state reset"
                );
                RecoveryResponse {
                    changed: true,
                    message: "state reset marker written".into(),
                    boot_meta_json: String::new(),
                }
            }
            _ => {
                return Err(Status::invalid_argument(
                    "recovery action must be force-slot, clear-staged-upgrade, or request-state-reset",
                ));
            }
        };

        if request.reboot {
            let _ = init_ctl_send("reboot", None).await;
            response.message.push_str("; reboot requested");
        }

        Ok(Response::new(response))
    }

    // ── SBOM ──────────────────────────────────────────────────────────────────

    async fn get_sbom(&self, req: Request<SbomRequest>) -> Result<Response<SbomResponse>, Status> {
        require_role(caller_role(&req), Role::Reader)?;
        let items = tokio::task::spawn_blocking(scan_sbom_files)
            .await
            .map_err(|e| Status::internal(format!("sbom scan task: {e}")))?;
        Ok(Response::new(SbomResponse { items }))
    }

    // ── Cluster members ───────────────────────────────────────────────────────

    async fn get_cluster_members(
        &self,
        req: Request<ClusterMembersRequest>,
    ) -> Result<Response<ClusterMembersResponse>, Status> {
        require_role(caller_role(&req), Role::Reader)?;
        // Members are registered at /run/katana/cluster-members.json by the
        // discovery forwarder (feature N). Return empty list if not configured.
        let members = read_cluster_members_from_disk();
        Ok(Response::new(ClusterMembersResponse { members }))
    }

    // ── Audit log ─────────────────────────────────────────────────────────────

    type GetAuditLogStream = Pin<Box<dyn Stream<Item = Result<AuditEvent, Status>> + Send>>;

    async fn get_audit_log(
        &self,
        req: Request<AuditLogRequest>,
    ) -> Result<Response<Self::GetAuditLogStream>, Status> {
        require_role(caller_role(&req), Role::Admin)?;
        let lines = req.into_inner().lines as usize;
        let log_path = "/var/log/katana/audit.log";
        let content = tokio::fs::read_to_string(log_path)
            .await
            .unwrap_or_default();
        let all_lines: Vec<String> = content.lines().map(String::from).collect();
        let selected: Vec<String> = if lines > 0 && all_lines.len() > lines {
            all_lines[all_lines.len() - lines..].to_vec()
        } else {
            all_lines
        };
        let events: Vec<AuditEvent> = selected
            .into_iter()
            .filter_map(|line| parse_audit_line(&line))
            .collect();
        let stream = async_stream::stream! {
            for ev in events {
                yield Ok(ev);
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    async fn get_disks(
        &self,
        _req: Request<GetDisksRequest>,
    ) -> Result<Response<GetDisksResponse>, Status> {
        // No role check — this is used pre-bootstrap with --insecure.
        let disks = tokio::task::spawn_blocking(scan_block_devices)
            .await
            .map_err(|e| Status::internal(format!("scan disks: {e}")))?;
        Ok(Response::new(GetDisksResponse { disks }))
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

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

/// Format a list of config diffs as a compact human-readable summary string.
fn format_diff_summary(diffs: &[katana_common::machine_config::ConfigDiff]) -> String {
    // Both values and dynamic map keys (labels, sysctls, artifact names)
    // can contain credentials. Report only the schema section that changed.
    let mut sections = std::collections::BTreeSet::new();
    for diff in diffs {
        let mut parts = diff.path.split('.');
        if let Some(field) = parts.next() {
            let section = match (field, parts.next()) {
                ("machine", Some(name)) => format!("machine.{name}"),
                _ => field.to_string(),
            };
            sections.insert(format!("  {section}"));
        }
    }
    sections.into_iter().collect::<Vec<_>>().join("\n")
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

/// Send a command to the katana-machine control socket at /run/katana/init.sock.
/// Returns the response string on success.
pub(crate) async fn init_ctl_send(cmd: &str, argument: Option<&str>) -> Result<String, Status> {
    init_ctl_send_at(std::path::Path::new("/run/katana/init.sock"), cmd, argument).await
}

pub(crate) async fn init_ctl_send_at(
    path: &std::path::Path,
    cmd: &str,
    argument: Option<&str>,
) -> Result<String, Status> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    let mut stream = UnixStream::connect(path)
        .await
        .map_err(|e| Status::unavailable(format!("init control socket unavailable: {e}")))?;

    let req = match argument {
        Some(name) => format!("{cmd} {name}\n"),
        None => format!("{cmd}\n"),
    };

    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| Status::internal(format!("init ctl write: {e}")))?;

    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .await
        .map_err(|e| Status::internal(format!("init ctl read: {e}")))?;

    String::from_utf8(buf).map_err(|_| Status::internal("init ctl: non-UTF8 response"))
}

// ── Security state helpers ────────────────────────────────────────────────────

fn read_security_state() -> SecurityStateResponse {
    // Secure Boot: read EFI variable (raw bytes: attrs(4) + value(1)).
    // Byte 4 is the secure boot flag: 1 = enabled.
    let (secure_boot_enabled, secure_boot_state) = read_secure_boot();

    // TPM: check presence of /dev/tpm0 or /dev/tpmrm0.
    let tpm_present =
        std::path::Path::new("/dev/tpm0").exists() || std::path::Path::new("/dev/tpmrm0").exists();

    // FIPS: /proc/sys/crypto/fips_enabled contains "1" when enabled.
    let fips_enabled = std::fs::read_to_string("/proc/sys/crypto/fips_enabled")
        .map(|s| s.trim() == "1")
        .unwrap_or(false);

    // Kernel module signing: modules_disabled=1 means no unsigned modules allowed.
    let kernel_modules_signed = std::fs::read_to_string("/proc/sys/kernel/modules_disabled")
        .map(|s| s.trim() == "1")
        .unwrap_or(false);

    let pcr_sha256_values = read_tpm_sha256_pcrs();

    SecurityStateResponse {
        secure_boot_enabled,
        tpm_present,
        fips_enabled,
        kernel_modules_signed,
        pcr_sha256_values,
        secure_boot_state,
    }
}

fn read_tpm_sha256_pcrs() -> std::collections::HashMap<u32, String> {
    let output = std::process::Command::new("tpm2_pcrread")
        .args(["sha256:0,2,4,7,9,10"])
        .output();
    let Ok(output) = output else {
        return std::collections::HashMap::new();
    };
    if !output.status.success() {
        return std::collections::HashMap::new();
    }
    parse_tpm2_pcrread_sha256(&String::from_utf8_lossy(&output.stdout))
}

fn issue_tpm_quote_blocking(request: TpmQuoteRequest) -> Result<TpmQuoteResponse, Box<Status>> {
    let pcrs = normalize_quote_pcrs(&request.pcrs).map_err(Status::invalid_argument)?;
    let nonce = decode_hex_bytes(&request.nonce_hex)
        .map_err(|error| Status::invalid_argument(format!("invalid nonce_hex: {error}")))?;
    if nonce.is_empty() {
        return Err(Status::invalid_argument("nonce_hex must not be empty").into());
    }

    let ak_context = configured_path("KATANA_TPM_AK_CONTEXT", "/var/lib/katana/tpm/ak.ctx");
    if !std::path::Path::new(&ak_context).exists() {
        return Err(Status::failed_precondition(format!(
            "TPM AK context not found at {ak_context}; provision one or set KATANA_TPM_AK_CONTEXT"
        ))
        .into());
    }
    let ak_public_path = configured_path("KATANA_TPM_AK_PUBLIC", "/var/lib/katana/tpm/ak.pub");
    let ak_cert_path = configured_path("KATANA_TPM_AK_CERT", "/var/lib/katana/tpm/ak.crt");

    let workdir = std::env::temp_dir().join(format!(
        "katana-tpm-quote-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    std::fs::create_dir_all(&workdir)
        .map_err(|error| Status::internal(format!("create quote workdir: {error}")))?;
    let nonce_path = workdir.join("nonce.bin");
    let quote_path = workdir.join("quote.bin");
    let sig_path = workdir.join("quote.sig");
    let pcr_path = workdir.join("pcr.bin");
    std::fs::write(&nonce_path, &nonce)
        .map_err(|error| Status::internal(format!("write quote nonce: {error}")))?;

    let pcr_selection = format!(
        "sha256:{}",
        pcrs.iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    );
    let output = std::process::Command::new("tpm2_quote")
        .args([
            "-c",
            &ak_context,
            "-l",
            &pcr_selection,
            "-q",
            nonce_path.to_str().unwrap_or_default(),
            "-m",
            quote_path.to_str().unwrap_or_default(),
            "-s",
            sig_path.to_str().unwrap_or_default(),
            "-o",
            pcr_path.to_str().unwrap_or_default(),
        ])
        .output()
        .map_err(|error| Status::failed_precondition(format!("run tpm2_quote: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let _ = std::fs::remove_dir_all(&workdir);
        return Err(
            Status::failed_precondition(format!("tpm2_quote failed: {}", stderr.trim())).into(),
        );
    }

    let quote_blob = read_binary_file(&quote_path, "quote blob")?;
    let signature = read_binary_file(&sig_path, "quote signature")?;
    let pcr_digest = read_binary_file(&pcr_path, "PCR digest")?;
    let ak_public_pem = std::fs::read_to_string(&ak_public_path).unwrap_or_default();
    let ak_cert_pem = std::fs::read_to_string(&ak_cert_path).unwrap_or_default();
    let pcr_sha256_values = read_tpm_sha256_pcrs()
        .into_iter()
        .filter(|(index, _)| pcrs.contains(index))
        .collect();
    let _ = std::fs::remove_dir_all(&workdir);

    Ok(TpmQuoteResponse {
        bank: "sha256".into(),
        pcrs,
        nonce_hex: hex_encode(&nonce),
        quote_blob,
        signature,
        pcr_digest,
        pcr_sha256_values,
        ak_public_pem,
        ak_cert_pem,
        verifier_hint:
            "tpm2_checkquote -u ak.pub -m quote.bin -s quote.sig -f pcr.bin -q nonce.bin".into(),
    })
}

fn normalize_quote_pcrs(pcrs: &[u32]) -> Result<Vec<u32>, String> {
    let mut pcrs = if pcrs.is_empty() {
        vec![0, 2, 4, 7, 9, 10]
    } else {
        pcrs.to_vec()
    };
    pcrs.sort_unstable();
    pcrs.dedup();
    if let Some(index) = pcrs.iter().find(|index| **index > 23) {
        return Err(format!("PCR index {index} is outside TPM2 PCR range 0..23"));
    }
    Ok(pcrs)
}

fn configured_path(name: &str, fallback: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

fn read_binary_file(path: &std::path::Path, label: &str) -> Result<Vec<u8>, Box<Status>> {
    std::fs::read(path).map_err(|error| Status::internal(format!("read {label}: {error}")).into())
}

fn decode_hex_bytes(input: &str) -> Result<Vec<u8>, String> {
    let mut value = input.trim();
    if let Some(stripped) = value.strip_prefix("0x") {
        value = stripped;
    }
    if !value.len().is_multiple_of(2) {
        return Err("hex string must have an even length".into());
    }
    let mut bytes = Vec::with_capacity(value.len() / 2);
    for idx in (0..value.len()).step_by(2) {
        let byte =
            u8::from_str_radix(&value[idx..idx + 2], 16).map_err(|error| error.to_string())?;
        bytes.push(byte);
    }
    Ok(bytes)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn parse_tpm2_pcrread_sha256(output: &str) -> std::collections::HashMap<u32, String> {
    let mut values = std::collections::HashMap::new();
    let mut in_sha256 = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed == "sha256:" || trimmed == "sha256" {
            in_sha256 = true;
            continue;
        }
        if trimmed.ends_with(':') && !trimmed.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
            in_sha256 = trimmed.trim_end_matches(':') == "sha256";
            continue;
        }
        if !in_sha256 {
            continue;
        }
        let Some((idx, value)) = trimmed.split_once(':') else {
            continue;
        };
        let Ok(index) = idx.trim().parse::<u32>() else {
            continue;
        };
        let digest = value.trim().trim_start_matches("0x").to_ascii_lowercase();
        if digest.len() == 64 && digest.chars().all(|ch| ch.is_ascii_hexdigit()) {
            values.insert(index, digest);
        }
    }
    values
}

fn read_secure_boot() -> (bool, String) {
    // EFI variable GUID for Global: 8be4df61-93ca-11d2-aa0d-00e098032b8c
    const GUID: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";
    let path = format!("/sys/firmware/efi/efivars/SecureBoot-{GUID}");
    match std::fs::read(&path) {
        Ok(bytes) if bytes.len() >= 5 => {
            let flag = bytes[4];
            let (enabled, state) = match flag {
                0 => (false, "disabled".to_string()),
                1 => (true, "enabled".to_string()),
                _ => (false, format!("unknown({})", flag)),
            };
            (enabled, state)
        }
        Ok(_) => (false, "malformed".to_string()),
        Err(_) => {
            // EFI not available or not enrolled.
            if std::path::Path::new("/sys/firmware/efi").exists() {
                (false, "setup-mode".to_string())
            } else {
                (false, "unavailable".to_string())
            }
        }
    }
}

// ── Diagnostics helpers ───────────────────────────────────────────────────────

fn run_diagnostics(pki_dir: &std::path::Path) -> DiagnosticsResponse {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let mut checks = Vec::new();
    let maintenance = std::path::Path::new("/run/katana/maintenance").exists();

    // 1. API cert expiry.
    let cert_pki_dir = if maintenance {
        std::env::var("KATANA_PKI_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| pki_dir.to_path_buf())
    } else {
        pki_dir.to_path_buf()
    };
    let cert_path = cert_pki_dir.join("server.crt");
    checks.push(check_cert_expiry(&cert_path, now));

    // The gateway is intentionally deferred while waiting for first-boot
    // configuration, so it is not an actionable maintenance-mode health check.
    if !maintenance {
        checks.push(check_gateway_loaded(now));
    }

    // 3. Service health via /run/katana/service-status.json.
    checks.extend(check_service_health(now, maintenance));

    // 4. Disk usage.
    checks.push(check_disk_usage("/var/lib/katana", now));

    DiagnosticsResponse { checks }
}

fn check_cert_expiry(cert_path: &std::path::Path, now_unix: i64) -> DiagnosticCheck {
    let name = "cert-expiry".to_string();
    let pem = match std::fs::read_to_string(cert_path) {
        Ok(p) => p,
        Err(_) => {
            return diag(
                name,
                DiagnosticStatus::DiagWarn,
                "cert file not found",
                now_unix,
            )
        }
    };
    // Parse NotAfter from PEM using a simple approach: find the expiry via openssl-like parsing.
    // For simplicity, check mtime of cert file as proxy: if modified > 89 days ago, warn.
    let metadata = match std::fs::metadata(cert_path) {
        Ok(m) => m,
        Err(_) => {
            return diag(
                name,
                DiagnosticStatus::DiagWarn,
                "cannot stat cert",
                now_unix,
            )
        }
    };
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let age_days = (now_unix - mtime) / 86400;
    let _ = pem; // cert content available for future full parsing
    if age_days > 89 {
        diag(
            name,
            DiagnosticStatus::DiagFail,
            &format!("cert is {age_days} days old (may be expired)"),
            now_unix,
        )
    } else if age_days > 80 {
        diag(
            name,
            DiagnosticStatus::DiagWarn,
            &format!("cert is {age_days} days old (approaching expiry)"),
            now_unix,
        )
    } else {
        diag(
            name,
            DiagnosticStatus::DiagOk,
            "cert within validity window",
            now_unix,
        )
    }
}

fn check_gateway_loaded(now_unix: i64) -> DiagnosticCheck {
    use crate::diagnostics::CheckStatus;

    let (name, status, message) = crate::diagnostics::check_gateway_loaded(std::path::Path::new(
        katana_gateway::control::RUNTIME_DIR,
    ));
    let status = match status {
        CheckStatus::Ok => DiagnosticStatus::DiagOk,
        CheckStatus::Warn => DiagnosticStatus::DiagWarn,
        CheckStatus::Fail => DiagnosticStatus::DiagFail,
    };
    diag(name, status, &message, now_unix)
}

fn check_service_health(now_unix: i64, maintenance: bool) -> Vec<DiagnosticCheck> {
    let content = std::fs::read_to_string("/run/katana/service-status.json").unwrap_or_default();
    let Ok(entries): Result<Vec<serde_json::Value>, _> = serde_json::from_str(&content) else {
        return vec![];
    };
    let critical: &[&str] = if maintenance {
        &["katana-api", "containerd"]
    } else {
        &["katana-api", "katana-gateway", "containerd"]
    };
    critical
        .iter()
        .map(|svc| {
            let state = entries
                .iter()
                .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some(*svc))
                .and_then(|v| v.get("state"))
                .and_then(|s| s.as_str())
                .unwrap_or("unknown");
            let status = if state == "running" {
                DiagnosticStatus::DiagOk
            } else if state == "pending" {
                DiagnosticStatus::DiagWarn
            } else {
                DiagnosticStatus::DiagFail
            };
            diag(
                format!("service-{svc}"),
                status,
                &format!("state={state}"),
                now_unix,
            )
        })
        .collect()
}

fn check_disk_usage(path: &str, now_unix: i64) -> DiagnosticCheck {
    let name = format!(
        "disk-usage-{}",
        path.trim_start_matches('/').replace('/', "-")
    );
    match nix::sys::statvfs::statvfs(path) {
        Ok(stat) => {
            let total = stat.blocks() * stat.block_size();
            let free = stat.blocks_free() * stat.block_size();
            if total == 0 {
                return diag(
                    name,
                    DiagnosticStatus::DiagWarn,
                    "cannot determine disk size",
                    now_unix,
                );
            }
            let used_pct = ((total - free) * 100 / total) as u32;
            if used_pct >= 95 {
                diag(
                    name,
                    DiagnosticStatus::DiagFail,
                    &format!("disk {used_pct}% full"),
                    now_unix,
                )
            } else if used_pct >= 85 {
                diag(
                    name,
                    DiagnosticStatus::DiagWarn,
                    &format!("disk {used_pct}% full"),
                    now_unix,
                )
            } else {
                diag(
                    name,
                    DiagnosticStatus::DiagOk,
                    &format!("disk {used_pct}% used"),
                    now_unix,
                )
            }
        }
        Err(_) => diag(
            name,
            DiagnosticStatus::DiagWarn,
            "statvfs failed (path not mounted?)",
            now_unix,
        ),
    }
}

fn diag(
    name: impl Into<String>,
    status: DiagnosticStatus,
    msg: &str,
    now_unix: i64,
) -> DiagnosticCheck {
    DiagnosticCheck {
        name: name.into(),
        status: status as i32,
        message: msg.to_string(),
        last_changed_unix: now_unix,
    }
}

// ── Boot status helpers ───────────────────────────────────────────────────────

fn read_boot_status() -> BootStatusResponse {
    let efi_available = std::path::Path::new("/sys/firmware/efi").exists();
    let meta = katana_common::boot_meta::BootMetaPartition::canonical()
        .read()
        .ok();
    let marker_confirmed = if efi_available {
        // Check Katana EFI confirmation variable.
        std::path::Path::new(
            "/sys/firmware/efi/efivars/KatanaBootConfirmed-7c436110-ab2a-4bbb-a880-fe41995c9f82",
        )
        .exists()
    } else {
        std::path::Path::new("/run/katana/boot-confirmed").exists()
    };
    let attempt_count = meta
        .as_ref()
        .map(|record| record.boot_attempts)
        .or_else(|| {
            std::fs::read_to_string("/run/katana/boot-attempts")
                .ok()
                .and_then(|s| s.trim().parse().ok())
        })
        .unwrap_or(0u32);
    let slot = meta
        .as_ref()
        .map(|record| record.active_slot.to_uppercase())
        .or_else(|| {
            std::fs::read_to_string("/run/katana/active-slot")
                .ok()
                .map(|s| s.trim().to_uppercase())
        })
        .unwrap_or_else(|| "A".to_string());
    let meta_confirmed = meta.as_ref().is_some_and(|record| {
        record.boot_attempts == 0
            && record.last_boot_slot.as_deref() == Some(record.active_slot.as_str())
    });
    let confirmed = marker_confirmed || meta_confirmed;
    let next_slot = meta
        .as_ref()
        .map(|record| record.next_slot.to_uppercase())
        .unwrap_or_default();
    let last_boot_slot = meta
        .as_ref()
        .and_then(|record| record.last_boot_slot.as_ref())
        .map(|slot| slot.to_uppercase())
        .unwrap_or_default();
    let meta_available = meta.is_some();
    let schematic_id = meta
        .as_ref()
        .and_then(|record| record.schematic_id.clone())
        .unwrap_or_default();
    let rootfs_sha256 = meta
        .as_ref()
        .and_then(|record| record.rootfs_sha256.clone())
        .unwrap_or_default();
    let verity_root_hash = meta
        .as_ref()
        .and_then(|record| record.verity_root_hash.clone())
        .unwrap_or_default();
    BootStatusResponse {
        slot,
        confirmed,
        attempt_count,
        efi_available,
        next_slot,
        last_boot_slot,
        meta_available,
        schematic_id,
        rootfs_sha256,
        verity_root_hash,
    }
}

// ── SBOM helpers ──────────────────────────────────────────────────────────────

fn scan_sbom_files() -> Vec<SbomItem> {
    let dirs = [
        "/usr/lib/katana/sbom",
        "/etc/katana/extensions.d",
        "/usr/lib/katana/extensions",
    ];
    let mut items = Vec::new();
    for dir in &dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(v): Result<serde_json::Value, _> = serde_json::from_str(&content) else {
                continue;
            };
            if path.file_name().and_then(|name| name.to_str()) == Some("installed.json") {
                if let Ok(extensions) = serde_json::from_value::<
                    Vec<katana_common::installer_artifact::ExtensionArtifact>,
                >(v.clone())
                {
                    items.extend(extensions.into_iter().map(|extension| SbomItem {
                        name: extension.name,
                        version: extension.compatible_version,
                        spdx_id: "KATANA-SYSTEM-EXTENSION".into(),
                        license: "NOASSERTION".into(),
                        supplier: extension.image,
                        checksum: extension.digest,
                    }));
                }
                continue;
            }
            // Parse SPDX JSON minimally.
            if let Some(packages) = v.get("packages").and_then(|p| p.as_array()) {
                for pkg in packages {
                    items.push(SbomItem {
                        name: pkg
                            .get("name")
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string(),
                        version: pkg
                            .get("versionInfo")
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string(),
                        spdx_id: pkg
                            .get("SPDXID")
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string(),
                        license: pkg
                            .get("licenseConcluded")
                            .and_then(|s| s.as_str())
                            .unwrap_or("NOASSERTION")
                            .to_string(),
                        supplier: pkg
                            .get("supplier")
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string(),
                        checksum: pkg
                            .get("checksums")
                            .and_then(|c| c.as_array())
                            .and_then(|arr| arr.first())
                            .and_then(|c| c.get("checksumValue"))
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string(),
                    });
                }
            }
        }
    }
    items
}

// ── Cluster members helpers ───────────────────────────────────────────────────

fn read_cluster_members_from_disk() -> Vec<ClusterMember> {
    let Ok(content) = std::fs::read_to_string("/run/katana/cluster-members.json") else {
        return vec![];
    };
    let Ok(arr): Result<Vec<serde_json::Value>, _> = serde_json::from_str(&content) else {
        return vec![];
    };
    arr.into_iter()
        .filter_map(|v| {
            Some(ClusterMember {
                node_id: v.get("node_id")?.as_str()?.to_string(),
                grpc_endpoint: v.get("grpc_endpoint")?.as_str()?.to_string(),
                vxlan_endpoint: v
                    .get("vxlan_endpoint")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                labels: v
                    .get("labels")
                    .and_then(|l| l.as_object())
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                            .collect()
                    })
                    .unwrap_or_default(),
                last_seen_unix: v
                    .get("last_seen_unix")
                    .and_then(|n| n.as_i64())
                    .unwrap_or(0),
            })
        })
        .collect()
}

// ── Service lifecycle helpers ───────────────────────────────────────────────

fn service_lifecycle_persistence_note() -> &'static str {
    "runtime-only service control; persistent desired state is managed by MachineConfig"
}

// ── Audit log helpers ─────────────────────────────────────────────────────────

fn parse_audit_line(line: &str) -> Option<AuditEvent> {
    // Minimal audit log line parser.
    // Format: type=USER_AUTH msg=audit(1234567890.123:456): key=val ...
    let event_type = line
        .split_whitespace()
        .find(|t| t.starts_with("type="))
        .and_then(|t| t.strip_prefix("type="))
        .unwrap_or("UNKNOWN")
        .to_string();
    let timestamp_unix = line
        .find("audit(")
        .and_then(|i| {
            let rest = &line[i + 6..];
            rest.split('.').next().and_then(|s| s.parse::<i64>().ok())
        })
        .unwrap_or(0);
    let mut fields = std::collections::HashMap::new();
    for token in line.split_whitespace() {
        if let Some((k, v)) = token.split_once('=') {
            if k != "type" && k != "msg" {
                fields.insert(k.to_string(), v.trim_matches('"').to_string());
            }
        }
    }
    Some(AuditEvent {
        timestamp_unix,
        event_type,
        fields,
    })
}

/// Scan /sys/block/ for block devices and return disk info.
fn scan_block_devices() -> Vec<DiskInfo> {
    let mut disks = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/block") else {
        return disks;
    };

    // Collect mounted devices to detect "in_use".
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();

        // Skip loop, ram, dm devices.
        if name.starts_with("loop")
            || name.starts_with("ram")
            || name.starts_with("dm-")
            || name.starts_with("zram")
        {
            continue;
        }

        let sys = format!("/sys/block/{name}");
        let dev = format!("/dev/{name}");

        // Size in 512-byte sectors → bytes.
        let size_bytes: u64 = std::fs::read_to_string(format!("{sys}/size"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
            * 512;

        // Skip zero-size devices.
        if size_bytes == 0 {
            continue;
        }

        let model = std::fs::read_to_string(format!("{sys}/device/model"))
            .unwrap_or_default()
            .trim()
            .to_string();

        let read_only = std::fs::read_to_string(format!("{sys}/ro"))
            .ok()
            .map(|s| s.trim() == "1")
            .unwrap_or(false);

        // Detect transport from device path / subsystem.
        let transport = if name.starts_with("nvme") {
            "nvme"
        } else if name.starts_with("vd") {
            "virtio"
        } else if name.starts_with("sd") {
            // Could be SATA or USB — check removable as heuristic.
            let removable = std::fs::read_to_string(format!("{sys}/removable"))
                .ok()
                .map(|s| s.trim() == "1")
                .unwrap_or(false);
            if removable {
                "usb"
            } else {
                "sata"
            }
        } else {
            "unknown"
        }
        .to_string();

        // Check if any partition of this device is mounted.
        let in_use = mounts.lines().any(|line| {
            line.split_whitespace()
                .next()
                .map(|d| d.starts_with(&dev))
                .unwrap_or(false)
        });

        disks.push(DiskInfo {
            device: dev,
            model,
            size_bytes,
            transport,
            read_only,
            in_use,
            partition_table: String::new(),
        });
    }

    disks.sort_by(|a, b| a.device.cmp(&b.device));
    disks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interceptor::CallerIdentity;

    #[tokio::test]
    async fn apply_config_diagnostics_do_not_echo_yaml_or_diff_values() {
        let api = MachineServiceImpl::default();
        let sentinel = "private-sentinel";
        let apply = |yaml: String, warnings_as_errors| {
            let mut request = Request::new(ApplyConfigRequest {
                config_yaml: yaml,
                mode: ApplyMode::DryRun as i32,
                warnings_as_errors,
                ..Default::default()
            });
            request.extensions_mut().insert(CallerIdentity {
                identity: "admin".into(),
                role: Some(Role::Admin),
            });
            api.apply_config(request)
        };
        for yaml in [
            format!("machine: {{install: {{disk: [{sentinel}]}}}}"),
            format!("machine: {{network: {{interfaces: [{{name: eth0, addresses: [{sentinel}]}}]}}}}"),
            format!("machine: {{network: {{interfaces: [{{name: {sentinel}, dhcp: true, addresses: [192.0.2.2/24]}}]}}}}"),
        ] {
            let status = apply(yaml, true).await.unwrap_err();
            assert_eq!(status.code(), tonic::Code::InvalidArgument);
            assert!(!status.message().contains(sentinel));
        }
        let yaml = format!("machine:\n  network:\n    interfaces: [{{name: {sentinel}, dhcp: true, addresses: [192.0.2.2/24]}}]\n  labels: {{{sentinel}: value}}\n  security:\n    ca: {{crt: cert, key: {sentinel}}}\n");
        let response = apply(yaml, false).await.unwrap().into_inner();
        assert!(response.diff_summary.contains("machine.security"));
        assert!(response.diff_summary.contains("machine.labels"));
        assert!(!response.diff_summary.contains(sentinel));
        assert!(!response.warnings.is_empty());
        assert!(!response.warnings.join(" ").contains(sentinel));
    }

    #[test]
    fn parses_tpm2_pcrread_sha256_output() {
        let values = parse_tpm2_pcrread_sha256(
            r#"
sha256:
  0 : 0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
  7: 0xBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB
"#,
        );
        assert_eq!(
            values.get(&0).map(String::as_str),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            values.get(&7).map(String::as_str),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
    }
}
