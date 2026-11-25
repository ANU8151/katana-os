use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_stream::stream;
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
use katana_scheduler::ResourceScheduler;
use katana_secrets::policy::PolicyStore;
use katana_storage::StorageManager;
use katana_tenant::TenantManager;

type WorkloadStatsStream = Pin<Box<dyn Stream<Item = Result<WorkloadStatsEvent, Status>> + Send>>;
type ExecStream = Pin<Box<dyn Stream<Item = Result<ExecEvent, Status>> + Send>>;

pub struct WorkloadServiceImpl {
    runtime: Arc<RuntimeManager>,
    tenants: Arc<TenantManager>,
    storage: Arc<StorageManager>,
    policy_store: Arc<PolicyStore>,
    dev_mode: bool,
    scheduler: Arc<ResourceScheduler>,
    reconcile_tx: broadcast::Sender<ReconcileTrigger>,
}

impl WorkloadServiceImpl {
    pub fn new(
        runtime: Arc<RuntimeManager>,
        tenants: Arc<TenantManager>,
        storage: Arc<StorageManager>,
        policy_store: Arc<PolicyStore>,
        dev_mode: bool,
        scheduler: Arc<ResourceScheduler>,
        reconcile_tx: broadcast::Sender<ReconcileTrigger>,
    ) -> Self {
        Self {
            runtime,
            tenants,
            storage,
            policy_store,
            dev_mode,
            scheduler,
            reconcile_tx,
        }
    }
}

// ── Error helpers ─────────────────────────────────────────────────────────────

fn runtime_err(error: KatanaRuntimeError) -> Status {
    let message = error.to_string();
    match error {
        KatanaRuntimeError::InvalidWorkload(_) => Status::invalid_argument(message),
        KatanaRuntimeError::WorkloadNotFound(_) => Status::not_found(message),
        KatanaRuntimeError::WorkloadNotRunning(_) => Status::failed_precondition(message),
        KatanaRuntimeError::WorkloadExists { .. } => Status::already_exists(message),
        _ => Status::internal(message),
    }
}

fn tenant_err(e: katana_tenant::error::TenantError) -> Status {
    Status::internal(e.to_string())
}

fn storage_err(e: katana_storage::StorageError) -> Status {
    Status::internal(e.to_string())
}

// ── Conversions ───────────────────────────────────────────────────────────────

fn summary_to_info(s: WorkloadSummary) -> WorkloadInfo {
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

    let created_at_ns = s
        .started_at
        .and_then(|t| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|now| {
                    // started_at is an Instant — approximate to wall clock
                    let elapsed = t.elapsed();
                    let started_wall = now.saturating_sub(elapsed);
                    started_wall.as_nanos() as u64
                })
        })
        .unwrap_or(0);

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

        // Resolve tenant → get netns path.
        let tenant_record = self
            .tenants
            .get_status(&r.tenant)
            .await
            .map_err(tenant_err)?;

        let netns_path = PathBuf::from(format!("/var/run/netns/{}", tenant_record.netns_name));

        // Resolve volume IDs and verify tenant ownership before recording the spec.
        let mut volume_mounts = Vec::new();
        for (index, mount) in r.storage_mounts.iter().enumerate() {
            let vol = self
                .storage
                .get_volume_stats(&mount.volume_id)
                .await
                .map_err(storage_err)?;

            if vol.tenant_id != r.tenant {
                return Err(Status::permission_denied(format!(
                    "volume '{}' does not belong to tenant '{}'",
                    mount.volume_id, r.tenant
                )));
            }

            let guest_path =
                if !mount.mount_path.is_empty() && mount.mount_path.starts_with("/dev/") {
                    PathBuf::from(&mount.mount_path)
                } else {
                    guest_disk_path(index)
                };

            volume_mounts.push(VolumeMount {
                volume_id: vol.id,
                guest_path,
                read_only: mount.read_only,
            });
        }

        let vm_id = self
            .runtime
            .create_workload(r, &netns_path, volume_mounts)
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
        let workloads = summaries.into_iter().map(summary_to_info).collect();

        Ok(Response::new(ListWorkloadsResponse { workloads }))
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

    type GetWorkloadStatsStream = WorkloadStatsStream;

    async fn get_workload_stats(
        &self,
        req: Request<WorkloadStatsRequest>,
    ) -> Result<Response<Self::GetWorkloadStatsStream>, Status> {
        let r = req.into_inner();
        let workload_id = r.workload_id.clone();
        let interval_ms = if r.interval_ms > 0 {
            r.interval_ms
        } else {
            1000
        };

        let scheduler = Arc::clone(&self.scheduler);
        let s = stream! {
            let mut prev_cpu: Option<(u64, std::time::Instant)> = None;
            loop {
                tokio::time::sleep(Duration::from_millis(interval_ms as u64)).await;

                let ts_ns = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as u64;

                let usage = scheduler.get_workload_usage(&workload_id).await;

                let cpu_pct = if let Ok(ref u) = usage {
                    let now = std::time::Instant::now();
                    let pct = prev_cpu.map(|(p, t)| {
                        let elapsed_us = now.duration_since(t).as_micros() as u64;
                        let delta = u.cpu_usage_usec.saturating_sub(p);
                        if elapsed_us > 0 {
                            (delta as f32 / elapsed_us as f32) * 100.0
                        } else {
                            0.0
                        }
                    }).unwrap_or(0.0);
                    prev_cpu = Some((u.cpu_usage_usec, now));
                    pct
                } else {
                    0.0
                };

                let (memory_used_mb, memory_limit_mb) = usage.as_ref().map(|u| {
                    (
                        u.memory_current_bytes / (1024 * 1024),
                        u.memory_peak_bytes / (1024 * 1024),
                    )
                }).unwrap_or((0, 0));

                let (disk_read_bytes, disk_write_bytes) =
                    scheduler.get_workload_io(&workload_id).await.unwrap_or((0, 0));

                yield Ok(WorkloadStatsEvent {
                    workload_id: workload_id.clone(),
                    cpu_usage_pct: cpu_pct,
                    memory_used_mb,
                    memory_limit_mb,
                    disk_read_bytes,
                    disk_write_bytes,
                    net_rx_bytes: 0,
                    net_tx_bytes: 0,
                    timestamp_ns: ts_ns,
                });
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

        let mut child = self
            .runtime
            .exec_workload(&r.workload_id, &r.command)
            .await
            .map_err(runtime_err)?;
        let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take())
        else {
            return Err(Status::internal("workload exec stream unavailable"));
        };

        let s = async_stream::try_stream! {
            let (mut stdout_open, mut stderr_open) = (true, true);
            let (mut stdout_buf, mut stderr_buf) = ([0; 4096], [0; 4096]);
            while stdout_open || stderr_open {
                let (read, is_stdout) = tokio::select! {
                    read = stdout.read(&mut stdout_buf), if stdout_open => (read, true),
                    read = stderr.read(&mut stderr_buf), if stderr_open => (read, false),
                };
                let count = read.map_err(|e| Status::internal(format!("read exec output: {e}")))?;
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
            let status = child.wait().await.map_err(|e| Status::internal(format!("wait for exec: {e}")))?;
            use std::os::unix::process::ExitStatusExt;
            yield ExecEvent {
                exit_code: status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or_default()),
                exited: true,
                ..Default::default()
            };
        };

        Ok(Response::new(Box::pin(s)))
    }
}

fn guest_disk_path(index: usize) -> PathBuf {
    let suffix = (b'b' + index.min(24) as u8) as char;
    PathBuf::from(format!("/dev/vd{suffix}"))
}
