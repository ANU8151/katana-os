use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::AsyncReadExt;
use tokio::sync::broadcast;
use tokio_stream::Stream;
use tonic::{Request, Response, Status};
use tracing::info;

use katana_controller::ReconcileTrigger;
use katana_proto::workload::workload_service_server::WorkloadService;
use katana_proto::workload::*;
use katana_runtime::error::KatanaRuntimeError;
use katana_runtime::runtime::{RuntimeManager, WorkloadSummary};
use katana_runtime::vm::VolumeMount;
use katana_secrets::policy::PolicyStore;
use katana_storage::StorageManager;
use katana_tenant::TenantManager;

type WorkloadStatsStream = Pin<Box<dyn Stream<Item = Result<WorkloadStatsEvent, Status>> + Send>>;
type ExecStream = Pin<Box<dyn Stream<Item = Result<ExecEvent, Status>> + Send>>;

mod logs;

pub struct WorkloadServiceImpl {
    runtime: Arc<RuntimeManager>,
    tenants: Arc<TenantManager>,
    storage: Arc<StorageManager>,
    policy_store: Arc<PolicyStore>,
    dev_mode: bool,
    reconcile_tx: broadcast::Sender<ReconcileTrigger>,
}

impl WorkloadServiceImpl {
    pub fn new(
        runtime: Arc<RuntimeManager>,
        tenants: Arc<TenantManager>,
        storage: Arc<StorageManager>,
        policy_store: Arc<PolicyStore>,
        dev_mode: bool,
        reconcile_tx: broadcast::Sender<ReconcileTrigger>,
    ) -> Self {
        Self {
            runtime,
            tenants,
            storage,
            policy_store,
            dev_mode,
            reconcile_tx,
        }
    }
}

// ── Error helpers ─────────────────────────────────────────────────────────────

fn runtime_err(error: KatanaRuntimeError) -> Status {
    let message = error.to_string();
    match error {
        KatanaRuntimeError::Secret(error) => super::secret::secret_status(error),
        KatanaRuntimeError::InvalidWorkload(_) => Status::invalid_argument(message),
        KatanaRuntimeError::WorkloadNotFound(_) => Status::not_found(message),
        KatanaRuntimeError::WorkloadNotRunning(_)
        | KatanaRuntimeError::ExecNotRunning { .. }
        | KatanaRuntimeError::ShuttingDown => Status::failed_precondition(message),
        KatanaRuntimeError::WorkloadExists { .. } | KatanaRuntimeError::PortInUse(_) => {
            Status::already_exists(message)
        }
        _ => Status::internal(message),
    }
}

fn tenant_err(e: katana_tenant::error::TenantError) -> Status {
    Status::internal(e.to_string())
}

fn storage_err(e: katana_storage::StorageError) -> Status {
    Status::internal(e.to_string())
}

impl WorkloadServiceImpl {
    async fn resolve_volume_mounts(
        &self,
        desired: &CreateWorkloadRequest,
    ) -> Result<Vec<VolumeMount>, Status> {
        // Resolve volume IDs and verify tenant ownership before recording the spec.
        let mut volume_mounts = Vec::new();
        let mut mount_destinations = HashSet::new();
        for (index, mount) in desired.storage_mounts.iter().enumerate() {
            let vol = self
                .storage
                .get_volume_stats(&mount.volume_id)
                .await
                .map_err(storage_err)?;

            if vol.tenant_id != desired.tenant {
                return Err(Status::permission_denied(format!(
                    "volume '{}' does not belong to tenant '{}'",
                    mount.volume_id, desired.tenant
                )));
            }

            let guest_path =
                storage_mount_path(&mount.mount_path, index).map_err(Status::invalid_argument)?;
            if !mount_destinations.insert(guest_path.clone()) {
                return Err(Status::invalid_argument(format!(
                    "duplicate storage mount destination {}",
                    guest_path.display()
                )));
            }

            volume_mounts.push(VolumeMount {
                volume_id: vol.id,
                guest_path,
                read_only: mount.read_only,
            });
        }
        Ok(volume_mounts)
    }
}

// ── Conversions ───────────────────────────────────────────────────────────────

pub(super) fn workload_age(started_at_unix: Option<i64>, now_unix: i64) -> Option<u64> {
    started_at_unix.map(|started| now_unix.saturating_sub(started).max(0) as u64)
}

fn summary_to_info(s: WorkloadSummary, now_unix: i64) -> WorkloadInfo {
    let state = match s.state.as_str() {
        "Pending" => WorkloadState::Pending,
        "Pulling" => WorkloadState::Pulling,
        "Starting" => WorkloadState::Creating,
        "Stopping" => WorkloadState::Stopping,
        "Running" => WorkloadState::Running,
        "Stopped" => WorkloadState::Stopped,
        "Failed" => WorkloadState::Failed,
        _ => WorkloadState::Unspecified,
    } as i32;

    // Preserve the existing Unix-nanosecond field for older CLI clients.
    let created_at_ns = s
        .started_at_unix
        .and_then(|timestamp| u64::try_from(timestamp).ok())
        .map_or(0, |timestamp| timestamp.saturating_mul(1_000_000_000));
    let age_seconds = workload_age(s.started_at_unix, now_unix);

    WorkloadInfo {
        workload_id: s.vm_id,
        name: s.workload_name,
        tenant: s.tenant,
        image: s.image,
        state,
        resources: Some(KataResources {
            vcpus: s.vcpus,
            memory_mb_min: s.memory_mb as u64,
            memory_mb_max: s.memory_mb as u64,
            hugepages: false,
            balloon: false,
        }),
        created_at_ns,
        ip: s.ip,
        ports: s.ports,
        vsock_cid: s.vsock_cid,
        started_at_unix: s.started_at_unix,
        age_seconds,
    }
}

// ── Service implementation ────────────────────────────────────────────────────

#[tonic::async_trait]
impl WorkloadService for WorkloadServiceImpl {
    async fn create_workload(
        &self,
        req: Request<CreateWorkloadRequest>,
    ) -> Result<Response<CreateWorkloadResponse>, Status> {
        let r = req.into_inner();
        self.runtime.validate_workload(&r).map_err(runtime_err)?;

        // Attestation gate: require at least one policy unless dev_mode.
        if !self.dev_mode && self.policy_store.list_policies(&r.tenant).await.is_empty() {
            return Err(Status::failed_precondition(format!(
                "tenant '{}' has no attestation policy",
                r.tenant
            )));
        }

        let _tenant_lifecycle = self.tenants.lock_workload_lifecycle().await;
        let tenant_record = self
            .tenants
            .get_status(&r.tenant)
            .await
            .map_err(tenant_err)?;

        let volume_mounts = self.resolve_volume_mounts(&r).await?;

        let vm_id = self
            .runtime
            .create_workload(r, &tenant_record, volume_mounts)
            .await
            .map_err(runtime_err)?;

        info!(vm_id, "workload queued");
        let _ = self
            .reconcile_tx
            .send(ReconcileTrigger::ResourceCreated(vm_id.clone()));
        Ok(Response::new(CreateWorkloadResponse { workload_id: vm_id }))
    }

    async fn list_workloads(
        &self,
        req: Request<ListWorkloadsRequest>,
    ) -> Result<Response<ListWorkloadsResponse>, Status> {
        let r = req.into_inner();
        let tenant_filter = if r.tenant.is_empty() {
            None
        } else {
            Some(r.tenant.as_str())
        };

        let summaries = self.runtime.list_workloads(tenant_filter).await;
        let now = chrono::Utc::now().timestamp();
        let workloads = summaries
            .into_iter()
            .map(|s| summary_to_info(s, now))
            .collect();

        Ok(Response::new(ListWorkloadsResponse { workloads }))
    }

    async fn get_workload(
        &self,
        req: Request<GetWorkloadRequest>,
    ) -> Result<Response<WorkloadInfo>, Status> {
        let workload = self
            .runtime
            .get_workload(&req.into_inner().workload_id)
            .await
            .map_err(runtime_err)?;
        Ok(Response::new(summary_to_info(
            workload,
            chrono::Utc::now().timestamp(),
        )))
    }

    async fn compare_workload(
        &self,
        req: Request<CompareWorkloadRequest>,
    ) -> Result<Response<CompareWorkloadResponse>, Status> {
        let request = req.into_inner();
        let desired = request
            .desired
            .ok_or_else(|| Status::invalid_argument("desired workload spec required"))?;
        self.runtime
            .validate_workload(&desired)
            .map_err(runtime_err)?;
        let mounts = self.resolve_volume_mounts(&desired).await?;
        let matches = self
            .runtime
            .compare_workload(&request.workload_id, &desired, &mounts)
            .await
            .map_err(runtime_err)?;
        if !matches
            && !self.dev_mode
            && self
                .policy_store
                .list_policies(&desired.tenant)
                .await
                .is_empty()
        {
            return Err(Status::failed_precondition(format!(
                "tenant '{}' has no attestation policy",
                desired.tenant
            )));
        }
        Ok(Response::new(CompareWorkloadResponse { matches }))
    }

    async fn delete_workload(
        &self,
        req: Request<DeleteWorkloadRequest>,
    ) -> Result<Response<DeleteWorkloadResponse>, Status> {
        let r = req.into_inner();

        // Finish cleanup even if the caller disconnects while a task is starting.
        let runtime = Arc::clone(&self.runtime);
        tokio::spawn(async move { runtime.delete_workload(&r.workload_id).await })
            .await
            .map_err(|error| Status::internal(error.to_string()))?
            .map_err(runtime_err)?;

        Ok(Response::new(DeleteWorkloadResponse {}))
    }

    type GetWorkloadLogsStream = logs::LogStream;

    async fn get_workload_logs(
        &self,
        req: Request<WorkloadLogsRequest>,
    ) -> Result<Response<Self::GetWorkloadLogsStream>, Status> {
        let r = req.into_inner();
        if r.tenant.is_empty() || r.workload_name.is_empty() {
            return Err(Status::invalid_argument(
                "tenant and workload name or ID are required",
            ));
        }
        let tenant = self
            .tenants
            .get_status(&r.tenant)
            .await
            .map_err(super::tenant::tenant_error)?;
        let workloads = self.runtime.list_workloads(None).await;
        let id = logs::resolve_target(
            &workloads,
            &tenant.name,
            &tenant.id.to_string(),
            &r.workload_name,
        )
        .map_err(|error| *error)?;
        let (path, deleted) = self.runtime.workload_log(id).await.map_err(runtime_err)?;
        Ok(Response::new(logs::stream(path, deleted, r)))
    }

    type GetWorkloadStatsStream = WorkloadStatsStream;

    async fn get_workload_stats(
        &self,
        req: Request<WorkloadStatsRequest>,
    ) -> Result<Response<Self::GetWorkloadStatsStream>, Status> {
        let r = req.into_inner();
        let workload_id = r.workload_id;
        let interval = Duration::from_millis(u64::from(if r.interval_ms == 0 {
            1000
        } else {
            r.interval_ms.max(100)
        }));
        let runtime = Arc::clone(&self.runtime);
        let initial = runtime
            .workload_stats(&workload_id)
            .await
            .map_err(runtime_err)?;
        let started = std::time::Instant::now();
        let s = async_stream::try_stream! {
            let mut previous = (initial.cpu_usec, started);
            loop {
                tokio::time::sleep(interval).await;
                let stats = runtime.workload_stats(&workload_id).await.map_err(runtime_err)?;
                let now = std::time::Instant::now();
                let cpu_usage_pct = katana_runtime::stats::cpu_percent(previous.0, stats.cpu_usec, now.duration_since(previous.1));
                previous = (stats.cpu_usec, now);
                yield WorkloadStatsEvent {
                    workload_id: workload_id.clone(),
                    cpu_usage_pct,
                    memory_used_mb: stats.memory_current / (1024 * 1024),
                    memory_limit_mb: stats.memory_limit / (1024 * 1024),
                    disk_read_bytes: stats.disk_read,
                    disk_write_bytes: stats.disk_write,
                    net_rx_bytes: stats.net_rx,
                    net_tx_bytes: stats.net_tx,
                    timestamp_ns: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64,
                };
            }
        };

        Ok(Response::new(Box::pin(s)))
    }

    type ExecInWorkloadStream = ExecStream;

    async fn exec_in_workload(
        &self,
        req: Request<ExecRequest>,
    ) -> Result<Response<Self::ExecInWorkloadStream>, Status> {
        let r = req.into_inner();

        let katana_runtime::containerd::TaskExec {
            mut stdout,
            mut stderr,
            mut exit,
        } = self
            .runtime
            .exec_workload(&r.workload_id, &r.command)
            .await
            .map_err(runtime_err)?;

        let s = async_stream::try_stream! {
            let (mut stdout_open, mut stderr_open) = (true, true);
            let (mut stdout_buf, mut stderr_buf) = ([0; 4096], [0; 4096]);
            let mut exit_code = None;
            while stdout_open || stderr_open {
                let read = tokio::select! {
                    status = &mut exit, if exit_code.is_none() => {
                        exec_exit_code(status).map(|code| {
                            exit_code = Some(code);
                            None
                        })
                    }
                    read = stdout.read(&mut stdout_buf), if stdout_open => exec_read(read, true),
                    read = stderr.read(&mut stderr_buf), if stderr_open => exec_read(read, false),
                };
                let Some((count, is_stdout)) = read.map_err(|error| *error)? else { continue };
                if is_stdout {
                    stdout_open = count != 0;
                    if stdout_open {
                        yield ExecEvent { stdout: stdout_buf[..count].to_vec(), ..Default::default() };
                    }
                } else {
                    stderr_open = count != 0;
                    if stderr_open {
                        yield ExecEvent { stderr: stderr_buf[..count].to_vec(), ..Default::default() };
                    }
                }
            }
            let exit_code = match exit_code {
                Some(code) => code,
                None => exec_exit_code(exit.await).map_err(|error| *error)?,
            };
            yield ExecEvent {
                exit_code,
                exited: true,
                ..Default::default()
            };
        };

        Ok(Response::new(Box::pin(s)))
    }
}

fn exec_read(
    read: std::io::Result<usize>,
    is_stdout: bool,
) -> Result<Option<(usize, bool)>, Box<Status>> {
    read.map(|count| Some((count, is_stdout)))
        .map_err(|error| Status::internal(format!("read exec output: {error}")).into())
}

fn exec_exit_code(
    status: Result<Result<i32, KatanaRuntimeError>, tokio::sync::oneshot::error::RecvError>,
) -> Result<i32, Box<Status>> {
    status
        .map_err(|error| Status::internal(format!("wait for exec: {error}")))?
        .map_err(|error| runtime_err(error).into())
}

fn storage_mount_path(requested: &str, index: usize) -> Result<PathBuf, String> {
    if requested.is_empty() {
        let suffix = (b'b' + index.min(24) as u8) as char;
        return Ok(PathBuf::from(format!("/dev/vd{suffix}")));
    }

    let path = Path::new(requested);
    let normalized: PathBuf = path.components().collect();
    if !path.is_absolute()
        || requested.as_bytes().contains(&0)
        || path
            .components()
            .any(|component| component == Component::ParentDir)
        || matches!(normalized.to_str(), Some("/" | "/dev" | "/proc" | "/sys"))
    {
        return Err(format!("invalid storage mount destination {requested:?}"));
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests;
