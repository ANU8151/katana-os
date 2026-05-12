use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_stream::stream;
use tokio_stream::Stream;
use tonic::{Request, Response, Status};
use tracing::info;

use katana_proto::workload::workload_service_server::WorkloadService;
use katana_proto::workload::*;
use katana_runtime::runtime::{RuntimeManager, WorkloadSummary};
use katana_runtime::vm::BlockDevice;
use katana_scheduler::ResourceScheduler;
use katana_secrets::policy::PolicyStore;
use katana_storage::volume::VolumeType;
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
}

impl WorkloadServiceImpl {
    pub fn new(
        runtime: Arc<RuntimeManager>,
        tenants: Arc<TenantManager>,
        storage: Arc<StorageManager>,
        policy_store: Arc<PolicyStore>,
        dev_mode: bool,
        scheduler: Arc<ResourceScheduler>,
    ) -> Self {
        Self {
            runtime,
            tenants,
            storage,
            policy_store,
            dev_mode,
            scheduler,
        }
    }
}

// ── Error helpers ─────────────────────────────────────────────────────────────

fn runtime_err(e: katana_runtime::error::KatanaRuntimeError) -> Status {
    Status::internal(e.to_string())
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
        "Creating" => WorkloadState::Creating,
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
        image: String::new(),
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

        // Resolve storage mounts → block devices.
        let mut block_devices: Vec<BlockDevice> = Vec::new();
        let mut attached_volume_ids: Vec<String> = Vec::new();
        for mount in &r.storage_mounts {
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

            let host_path = vol
                .dm_name
                .as_deref()
                .map(|n| PathBuf::from(format!("/dev/mapper/{n}")))
                .unwrap_or_else(|| vol.backing_path.clone());

            let guest_path = if mount.mount_path.is_empty() {
                match vol.volume_type {
                    VolumeType::Block => PathBuf::from(format!("/dev/katana-{}", vol.id)),
                    VolumeType::File => PathBuf::from(format!("/mnt/katana/{}", vol.name)),
                }
            } else {
                PathBuf::from(&mount.mount_path)
            };

            if let Err(e) = self
                .storage
                .attach_volume(
                    &vol.id,
                    &r.name,
                    &guest_path.to_string_lossy(),
                    mount.read_only,
                )
                .await
            {
                for volume_id in attached_volume_ids {
                    let _ = self.storage.detach_volume(&volume_id, &r.name).await;
                }
                return Err(storage_err(e));
            }
            attached_volume_ids.push(vol.id.clone());

            block_devices.push(BlockDevice {
                path: host_path,
                guest_path,
                read_only: mount.read_only,
                serial: vol.id,
            });
        }

        // Use the first storage mount's path as the rootfs, or fall back to
        // the kata guest rootfs embedded in the system.
        let rootfs_path = PathBuf::from("/var/lib/katana/kata-rootfs");

        info!(
            tenant = %r.tenant,
            workload = %r.name,
            image = %r.image,
            "creating workload"
        );

        let workload_name = r.name.clone();
        let vm_id = match self
            .runtime
            .create_workload(r, &netns_path, &rootfs_path, block_devices)
            .await
        {
            Ok(vm_id) => vm_id,
            Err(e) => {
                for volume_id in attached_volume_ids {
                    let _ = self.storage.detach_volume(&volume_id, &workload_name).await;
                }
                return Err(runtime_err(e));
            }
        };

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

        let summary = self
            .runtime
            .get_workload(&r.workload_id)
            .await
            .map_err(runtime_err)?;

        self.runtime
            .delete_workload(&r.workload_id)
            .await
            .map_err(runtime_err)?;

        for volume_id in summary.volume_ids {
            let _ = self
                .storage
                .detach_volume(&volume_id, &summary.workload_name)
                .await;
        }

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

        // Look up the vsock CID for the workload.
        let vsock_cid = self
            .runtime
            .get_vsock_cid(&r.workload_id)
            .await
            .ok_or_else(|| Status::not_found(format!("workload '{}' not found", r.workload_id)))?;

        let workload_id = r.workload_id.clone();
        let command = r.command.clone();

        let s = async_stream::stream! {
            // Connect to kata-agent via AF_VSOCK.
            let agent = match katana_runtime::agent::AgentClient::connect(vsock_cid).await {
                Ok(a) => a,
                Err(e) => {
                    yield Err(Status::internal(format!("agent connect failed: {e}")));
                    return;
                }
            };

            // Send exec request and get the output stream.
            let exec_stream = match agent.exec(&workload_id, command, vec![]).await {
                Ok(s) => s,
                Err(e) => {
                    yield Err(Status::internal(format!("exec failed: {e}")));
                    return;
                }
            };

            // Stream output chunks back to the caller.
            // ExecStream is not Send, so use block_in_place to read synchronously.
            loop {
                let chunk = tokio::task::block_in_place(|| exec_stream.read_chunk());
                match chunk {
                    Some(data) => {
                        yield Ok(ExecEvent {
                            stdout: data,
                            stderr: vec![],
                            exit_code: 0,
                            exited: false,
                        });
                    }
                    None => {
                        // Stream ended — signal exit.
                        yield Ok(ExecEvent {
                            stdout: vec![],
                            stderr: vec![],
                            exit_code: 0,
                            exited: true,
                        });
                        return;
                    }
                }
            }
        };

        Ok(Response::new(Box::pin(s)))
    }
}
