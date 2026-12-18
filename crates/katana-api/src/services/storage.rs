use std::sync::Arc;

use chrono::Utc;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use katana_proto::storage::storage_service_server::StorageService;
use katana_proto::storage::*;
use katana_runtime::RuntimeManager;
use katana_storage::crypt;
use katana_storage::nas::record::{
    IscsiConfig, NasConfig, NasRecord, NasState, NasType, NfsConfig, SmbConfig,
};
use katana_storage::nas::NasAttachResult;
use katana_storage::volume::{VolumeRecord, VolumeType as InternalVolumeType};
use katana_storage::StorageError;
use katana_storage::{volume_used_gib, StorageManager};

pub struct StorageServiceImpl {
    manager: Arc<StorageManager>,
    runtime: Arc<RuntimeManager>,
}

impl StorageServiceImpl {
    pub fn new(manager: Arc<StorageManager>, runtime: Arc<RuntimeManager>) -> Self {
        Self { manager, runtime }
    }

    async fn lock_mutation(&self) -> Result<tokio::sync::RwLockReadGuard<'_, ()>, Status> {
        self.runtime
            .lock_storage_mutation()
            .await
            .map_err(|error| Status::failed_precondition(error.to_string()))
    }
}

fn storage_err(e: StorageError) -> Status {
    match e {
        StorageError::InvalidVolumeRequest(_) | StorageError::VolumeAlreadyExists { .. } => {
            Status::invalid_argument(e.to_string())
        }
        StorageError::VolumeNotFound { .. } => Status::not_found(e.to_string()),
        StorageError::VolumeInUse { .. } => Status::failed_precondition(e.to_string()),
        _ => Status::internal(e.to_string()),
    }
}

#[tonic::async_trait]
impl StorageService for StorageServiceImpl {
    async fn create_volume(
        &self,
        req: Request<CreateVolumeRequest>,
    ) -> Result<Response<CreateVolumeResponse>, Status> {
        let _mutation = self.lock_mutation().await?;
        let r = req.into_inner();

        let vol_type = match r.r#type {
            1 => InternalVolumeType::File,
            _ => InternalVolumeType::Block,
        };

        let volume_id = self
            .manager
            .create_volume(
                &r.tenant_id,
                &r.name,
                r.size_gib,
                vol_type,
                r.encrypted,
                r.lock_to_state,
                if r.nas_id.is_empty() {
                    None
                } else {
                    Some(r.nas_id.as_str())
                },
            )
            .await
            .map_err(storage_err)?;

        Ok(Response::new(CreateVolumeResponse { volume_id }))
    }

    async fn delete_volume(
        &self,
        req: Request<DeleteVolumeRequest>,
    ) -> Result<Response<DeleteVolumeResponse>, Status> {
        let _mutation = self.lock_mutation().await?;
        let r = req.into_inner();

        self.manager
            .delete_volume(&r.volume_id, r.force)
            .await
            .map_err(storage_err)?;

        Ok(Response::new(DeleteVolumeResponse {}))
    }

    async fn attach_volume(
        &self,
        req: Request<AttachVolumeRequest>,
    ) -> Result<Response<AttachVolumeResponse>, Status> {
        let _mutation = self.lock_mutation().await?;
        let r = req.into_inner();

        self.manager
            .attach_volume(&r.volume_id, &r.workload_id, &r.mount_path, r.read_only)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(AttachVolumeResponse {}))
    }

    async fn detach_volume(
        &self,
        req: Request<DetachVolumeRequest>,
    ) -> Result<Response<DetachVolumeResponse>, Status> {
        let _mutation = self.lock_mutation().await?;
        let r = req.into_inner();

        self.manager
            .detach_volume(&r.volume_id, &r.workload_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(DetachVolumeResponse {}))
    }

    async fn list_volumes(
        &self,
        req: Request<ListVolumesRequest>,
    ) -> Result<Response<ListVolumesResponse>, Status> {
        let r = req.into_inner();

        let volumes = self.manager.list_volumes(&r.tenant_id).await;

        let volume_infos: Vec<VolumeInfo> = volumes.into_iter().map(volume_info).collect();

        Ok(Response::new(ListVolumesResponse {
            volumes: volume_infos,
        }))
    }

    async fn create_snapshot(
        &self,
        req: Request<CreateSnapshotRequest>,
    ) -> Result<Response<CreateSnapshotResponse>, Status> {
        let _mutation = self.lock_mutation().await?;
        let r = req.into_inner();

        let snapshot_id = self
            .manager
            .create_snapshot(&r.volume_id, &r.name)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(CreateSnapshotResponse { snapshot_id }))
    }

    async fn list_snapshots(
        &self,
        req: Request<ListSnapshotsRequest>,
    ) -> Result<Response<ListSnapshotsResponse>, Status> {
        let r = req.into_inner();
        let records = self.manager.list_snapshots(&r.tenant_id).await;
        let snapshots = records
            .into_iter()
            .map(|s| SnapshotInfo {
                snapshot_id: s.id,
                volume_id: s.volume_id,
                name: s.name,
                created_at: s.created_at.to_rfc3339(),
            })
            .collect();
        Ok(Response::new(ListSnapshotsResponse { snapshots }))
    }

    async fn restore_snapshot(
        &self,
        req: Request<RestoreSnapshotRequest>,
    ) -> Result<Response<RestoreSnapshotResponse>, Status> {
        let _mutation = self.lock_mutation().await?;
        let r = req.into_inner();

        let volume_id = self
            .manager
            .restore_snapshot(&r.snapshot_id, &r.new_volume_name)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(RestoreSnapshotResponse { volume_id }))
    }

    async fn get_volume_stats(
        &self,
        req: Request<VolumeStatsRequest>,
    ) -> Result<Response<VolumeStatsResponse>, Status> {
        let r = req.into_inner();

        let vol = self
            .manager
            .get_volume_stats(&r.volume_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        let used = volume_used_gib(&vol);

        let loop_device = loop_device(&vol);
        let device_path = volume_device_path(&vol, loop_device.as_deref());

        Ok(Response::new(VolumeStatsResponse {
            volume_id: vol.id,
            name: vol.name,
            r#type: match vol.volume_type {
                InternalVolumeType::Block => 0,
                InternalVolumeType::File => 1,
            },
            size_gib: vol.size_gib,
            used_gib: used,
            encrypted: vol.encrypted,
            attached_to: vol.attached_to,
            backing_path: vol.backing_path.display().to_string(),
            loop_device: loop_device.unwrap_or_default(),
            device_path,
            backend: vol.backend.label().to_string(),
            nas_id: vol.backend.nas_id().unwrap_or_default().to_string(),
        }))
    }

    // ── NAS operations ───────────────────────────────────────────────────

    async fn attach_nas(
        &self,
        req: Request<AttachNasRequest>,
    ) -> Result<Response<AttachNasResponse>, Status> {
        let _mutation = self.lock_mutation().await?;
        let r = req.into_inner();

        let nas_type = match r.r#type {
            1 => NasType::Smb,
            2 => NasType::Iscsi,
            _ => NasType::Nfs,
        };

        let name = if r.name.is_empty() {
            format!("nas-{}", &Uuid::new_v4().to_string()[..8])
        } else {
            r.name.clone()
        };

        let config = build_nas_config(nas_type, &r);

        let record = NasRecord {
            id: Uuid::new_v4().to_string(),
            name: name.clone(),
            tenant: r.tenant_id.clone(),
            nas_type,
            config,
            state: NasState::Disconnected,
            attached_to: Vec::new(),
            created_at: Utc::now(),
            mount_point: None,
        };

        let result = self
            .manager
            .attach_nas(&r.tenant_id, record)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        let result_path = match &result {
            NasAttachResult::SharedFs { socket_path } => socket_path.display().to_string(),
            NasAttachResult::BlockDevice { path } => path.display().to_string(),
        };

        // Get NAS ID from the stored record.
        let nas_records = self.manager.list_nas(Some(&r.tenant_id)).await;
        let nas_id = nas_records
            .iter()
            .find(|n| n.name == name)
            .map(|n| n.id.clone())
            .unwrap_or_default();

        Ok(Response::new(AttachNasResponse {
            nas_id,
            result_path,
        }))
    }

    async fn detach_nas(
        &self,
        req: Request<DetachNasRequest>,
    ) -> Result<Response<DetachNasResponse>, Status> {
        let _mutation = self.lock_mutation().await?;
        let r = req.into_inner();

        // If we have a name and tenant, use those directly.
        if !r.name.is_empty() && !r.tenant_id.is_empty() {
            self.manager
                .detach_nas(&r.tenant_id, &r.name)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
        } else if !r.nas_id.is_empty() {
            // Lookup by ID.
            let record = self
                .manager
                .get_nas_by_id(&r.nas_id)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;

            self.manager
                .detach_nas(&record.tenant, &record.name)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
        } else {
            return Err(Status::invalid_argument(
                "either nas_id or (tenant_id + name) required",
            ));
        }

        Ok(Response::new(DetachNasResponse {}))
    }

    async fn list_nas(
        &self,
        req: Request<ListNasRequest>,
    ) -> Result<Response<ListNasResponse>, Status> {
        let r = req.into_inner();

        let tenant = if r.tenant_id.is_empty() {
            None
        } else {
            Some(r.tenant_id.as_str())
        };

        let records = self.manager.list_nas(tenant).await;

        let mounts: Vec<NasInfo> = records
            .into_iter()
            .map(|r| {
                let (server, share) = extract_server_share(&r.config);
                NasInfo {
                    nas_id: r.id,
                    name: r.name,
                    tenant_id: r.tenant,
                    r#type: match r.nas_type {
                        NasType::Nfs => 0,
                        NasType::Smb => 1,
                        NasType::Iscsi => 2,
                    },
                    server,
                    share,
                    state: r.state.to_string(),
                    mount_point: r
                        .mount_point
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                }
            })
            .collect();

        Ok(Response::new(ListNasResponse { mounts }))
    }

    // ── Secret operations ────────────────────────────────────────────────

    async fn store_secret(
        &self,
        req: Request<StoreSecretRequest>,
    ) -> Result<Response<StoreSecretResponse>, Status> {
        let _mutation = self.lock_mutation().await?;
        let r = req.into_inner();

        self.manager
            .store_secret(&r.tenant_id, &r.secret_name, &r.username, &r.password)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(StoreSecretResponse {}))
    }

    async fn list_secrets(
        &self,
        req: Request<ListSecretsRequest>,
    ) -> Result<Response<ListSecretsResponse>, Status> {
        let r = req.into_inner();

        let names = self.manager.list_secrets(&r.tenant_id);

        let secrets: Vec<SecretInfo> = names
            .into_iter()
            .map(|name| SecretInfo {
                name,
                tenant_id: r.tenant_id.clone(),
            })
            .collect();

        Ok(Response::new(ListSecretsResponse { secrets }))
    }

    async fn delete_secret(
        &self,
        req: Request<DeleteSecretRequest>,
    ) -> Result<Response<DeleteSecretResponse>, Status> {
        let _mutation = self.lock_mutation().await?;
        let r = req.into_inner();

        self.manager
            .delete_secret(&r.tenant_id, &r.secret_name)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(DeleteSecretResponse {}))
    }
}

fn volume_info(v: VolumeRecord) -> VolumeInfo {
    let used = volume_used_gib(&v);
    let loop_device = loop_device(&v);
    let device_path = volume_device_path(&v, loop_device.as_deref());

    VolumeInfo {
        volume_id: v.id,
        tenant_id: v.tenant_id,
        name: v.name,
        r#type: match v.volume_type {
            InternalVolumeType::Block => 0,
            InternalVolumeType::File => 1,
        },
        size_gib: v.size_gib,
        used_gib: used,
        encrypted: v.encrypted,
        attached_to: v.attached_to,
        backing_path: v.backing_path.display().to_string(),
        loop_device: loop_device.unwrap_or_default(),
        device_path,
        backend: v.backend.label().to_string(),
        nas_id: v.backend.nas_id().unwrap_or_default().to_string(),
    }
}

fn loop_device(v: &VolumeRecord) -> Option<String> {
    crypt::find_loop_device(&v.backing_path).ok().flatten()
}

fn volume_device_path(v: &VolumeRecord, loop_device: Option<&str>) -> String {
    if v.encrypted {
        v.dm_name
            .as_ref()
            .map(|dm| format!("/dev/mapper/{dm}"))
            .unwrap_or_default()
    } else {
        loop_device.unwrap_or_default().to_string()
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Build a NasConfig from the proto request fields.
fn build_nas_config(nas_type: NasType, req: &AttachNasRequest) -> NasConfig {
    match nas_type {
        NasType::Nfs => NasConfig::Nfs(NfsConfig {
            server: req.server.clone(),
            export: req.share.clone(),
            mount_path_in_vm: req.mount_path.clone().into(),
            options: req
                .options
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(","),
            use_krb5: req.options.get("sec").is_some_and(|v| v.contains("krb5")),
        }),
        NasType::Smb => NasConfig::Smb(SmbConfig {
            server: req.server.clone(),
            share: req.share.clone(),
            mount_path_in_vm: req.mount_path.clone().into(),
            domain: req.options.get("domain").cloned(),
            credentials_secret: req
                .options
                .get("credentials_secret")
                .cloned()
                .unwrap_or_default(),
        }),
        NasType::Iscsi => NasConfig::Iscsi(IscsiConfig {
            portal: format!(
                "{}:{}",
                req.server,
                req.options.get("port").map_or("3260", |v| v.as_str())
            ),
            iqn: req.share.clone(),
            lun: req
                .options
                .get("lun")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            initiator_name: req
                .options
                .get("initiator_name")
                .cloned()
                .unwrap_or_default(),
            credentials_secret: req.options.get("credentials_secret").cloned(),
        }),
    }
}

/// Extract server and share/export from NasConfig for proto response.
fn extract_server_share(config: &NasConfig) -> (String, String) {
    match config {
        NasConfig::Nfs(c) => (c.server.clone(), c.export.clone()),
        NasConfig::Smb(c) => (c.server.clone(), c.share.clone()),
        NasConfig::Iscsi(c) => (c.portal.clone(), c.iqn.clone()),
    }
}
