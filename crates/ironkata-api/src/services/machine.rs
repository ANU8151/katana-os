use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio_stream::Stream;
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use ironkata_proto::machine::machine_service_server::MachineService;
use ironkata_proto::machine::*;

type LogsStream = Pin<Box<dyn Stream<Item = Result<LogEvent, Status>> + Send>>;
type StatsStream = Pin<Box<dyn Stream<Item = Result<StatsEvent, Status>> + Send>>;
type UpgradeStream = Pin<Box<dyn Stream<Item = Result<UpgradeEvent, Status>> + Send>>;

pub struct MachineServiceImpl {
    /// Runtime maintenance flag. Toggled by EnterMaintenance / ExitMaintenance RPCs.
    /// Also persisted to /run/ironkata/maintenance for ironkata-init to read.
    pub maintenance: Arc<AtomicBool>,
}

impl MachineServiceImpl {
    /// Create a new MachineServiceImpl.
    ///
    /// The initial maintenance state is read from `/run/ironkata/maintenance` if that
    /// file exists (written by ironkata-init when booted with `ironkata.maintenance=1`).
    pub fn new() -> Self {
        let active = std::path::Path::new("/run/ironkata/maintenance").exists();
        if active {
            warn!("maintenance mode active (detected /run/ironkata/maintenance)");
        }
        Self {
            maintenance: Arc::new(AtomicBool::new(active)),
        }
    }
}

impl Default for MachineServiceImpl {
    fn default() -> Self {
        Self::new()
    }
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

    async fn apply_config(
        &self,
        _req: Request<ApplyConfigRequest>,
    ) -> Result<Response<ApplyConfigResponse>, Status> {
        Err(Status::unimplemented("apply_config coming in part 10"))
    }

    async fn reboot(
        &self,
        req: Request<RebootRequest>,
    ) -> Result<Response<RebootResponse>, Status> {
        let reason = &req.get_ref().reason;
        info!(reason, "reboot requested via API");
        Err(Status::unimplemented(
            "reboot coming in part 10 (requires init coordination)",
        ))
    }

    async fn shutdown(
        &self,
        req: Request<ShutdownRequest>,
    ) -> Result<Response<ShutdownResponse>, Status> {
        let reason = &req.get_ref().reason;
        info!(reason, "shutdown requested via API");
        Err(Status::unimplemented(
            "shutdown coming in part 10 (requires init coordination)",
        ))
    }

    type LogsStream = LogsStream;

    async fn logs(&self, req: Request<LogsRequest>) -> Result<Response<Self::LogsStream>, Status> {
        let params = req.into_inner();
        info!(
            service = %params.service,
            tail = params.tail,
            follow = params.follow,
            "logs stream requested"
        );

        Err(Status::unimplemented("logs streaming coming in part 10"))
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

    async fn upgrade(
        &self,
        req: Request<UpgradeRequest>,
    ) -> Result<Response<Self::UpgradeStream>, Status> {
        let params = req.into_inner();
        info!(image = %params.image, preserve = params.preserve, "upgrade requested");

        let (tx, mut rx) = tokio::sync::mpsc::channel::<(u32, String)>(16);

        // Spawn the upgrade task
        let image = params.image.clone();
        tokio::spawn(async move {
            let slot = crate::upgrade::Slot::B; // always upgrade to B slot
            if let Err(e) = crate::upgrade::perform_upgrade(&image, slot, tx.clone()).await {
                let _ = tx.send((0, format!("Error: {e}"))).await;
            }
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
        let reason = req.into_inner().reason;
        info!(reason, "entering maintenance mode");
        self.maintenance.store(true, Ordering::Relaxed);
        let _ = std::fs::create_dir_all("/run/ironkata");
        let _ = std::fs::write("/run/ironkata/maintenance", "1");
        let _ = std::fs::write("/run/ironkata/boot-phase", "Maintenance");
        Ok(Response::new(MaintenanceResponse {
            active: true,
            message: format!("maintenance mode enabled: {reason}"),
        }))
    }

    async fn exit_maintenance(
        &self,
        _req: Request<MaintenanceRequest>,
    ) -> Result<Response<MaintenanceResponse>, Status> {
        info!("exiting maintenance mode");
        self.maintenance.store(false, Ordering::Relaxed);
        let _ = std::fs::remove_file("/run/ironkata/maintenance");
        let _ = std::fs::write("/run/ironkata/boot-phase", "Running");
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
                    cpu_usage_pct: 0.0, // real CPU delta in part 10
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
