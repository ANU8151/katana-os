#![deny(unsafe_code)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use tokio::sync::RwLock;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::config::StorageConfig;
use crate::crypt::{self, KeyGuard};
use crate::error::{Result, StorageError};
use crate::nas::record::NasRecord;
use crate::nas::{self, NasManager};
use crate::snapshot as dm_snapshot;
use crate::state_lock;
use crate::tpm;
use crate::virtiofsd::VirtiofsdHandle;
use crate::volume::{
    SnapshotRecord, VolumeBackend, VolumeRecord, VolumeState, VolumeStore, VolumeType,
};

#[derive(Debug, Clone)]
pub struct VolumeBlockDevice {
    pub volume_id: String,
    pub name: String,
    pub backing_path: PathBuf,
    pub loop_device: Option<String>,
    pub device_path: PathBuf,
}

/// The main storage engine orchestrator.
pub struct StorageManager {
    config: StorageConfig,
    store: Arc<RwLock<VolumeStore>>,
    virtiofsd_handles: Arc<RwLock<HashMap<String, VirtiofsdHandle>>>,
    nas_manager: NasManager,
}

impl StorageManager {
    /// Create and initialize the storage manager.
    ///
    /// On startup, reconciles volumes that were in "Opened" or "Attached" state
    /// (e.g. after a node reboot).
    pub async fn new(config: StorageConfig) -> Result<Self> {
        // Ensure data directories exist.
        std::fs::create_dir_all(&config.tenant_data_dir)?;
        std::fs::create_dir_all(&config.virtiofsd_socket_dir)?;

        let store = VolumeStore::load(config.state_file.clone())?;

        let nas_manager = NasManager::new(config.clone()).await?;

        let mgr = Self {
            config,
            store: Arc::new(RwLock::new(store)),
            virtiofsd_handles: Arc::new(RwLock::new(HashMap::new())),
            nas_manager,
        };

        // Reconcile stale states from previous boot.
        mgr.reconcile().await;

        Ok(mgr)
    }

    /// Reconcile volumes after a reboot.
    ///
    /// Volumes in Opened/Attached state need their dm devices re-opened
    /// or marked as Closed if the backing store is gone.
    async fn reconcile(&self) {
        let mut store = self.store.write().await;

        for vol in store.volumes.values_mut() {
            if matches!(
                vol.state,
                VolumeState::Opened | VolumeState::Attached | VolumeState::Detached
            ) {
                match vol.has_active_device() {
                    Ok(true) => continue,
                    Err(error) => {
                        warn!(volume_id = %vol.id, %error, "could not determine volume device presence");
                        continue;
                    }
                    Ok(false) => {}
                }
                warn!(
                    volume_id = %vol.id,
                    prev_state = %vol.state,
                    "reconciling stale volume after reboot"
                );

                // Clear attachment info and mark as Closed.
                vol.attached_to.clear();
                vol.mount_path = None;
                vol.state = VolumeState::Closed;
                vol.updated_at = Utc::now();
            }
        }

        if let Err(e) = store.save() {
            error!(error = %e, "failed to save reconciled state");
        }
    }

    // ── Volume lifecycle ─────────────────────────────────────────────────

    /// Create a new volume.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_volume(
        &self,
        tenant_id: &str,
        name: &str,
        size_gib: u64,
        volume_type: VolumeType,
        encrypted: bool,
        lock_to_state: bool,
        nas_id: Option<&str>,
    ) -> Result<String> {
        validate_component("tenant_id", tenant_id)?;
        validate_volume_name(name)?;
        if size_gib == 0 {
            return Err(StorageError::InvalidVolumeRequest(
                "size_gib must be greater than zero".into(),
            ));
        }

        if !encrypted {
            info!("unencrypted volume request upgraded to LUKS2 encryption");
        }
        let encrypted = true;
        let volume_id = Uuid::new_v4().to_string();
        let dm_name = dm_name(tenant_id, &volume_id);

        {
            let store = self.store.read().await;
            if store
                .volumes
                .values()
                .any(|v| v.tenant_id == tenant_id && v.name == name)
            {
                return Err(StorageError::VolumeAlreadyExists {
                    tenant_id: tenant_id.to_string(),
                    name: name.to_string(),
                });
            }
        }

        // Resolve the STATE-bound key before allocating the backing file or
        // loop device, since UUID discovery can fail in maintenance mode.
        let guard = self.derive_volume_key(tenant_id, &volume_id, lock_to_state)?;
        let (backend, backing_path) = if let Some(nas_id) = nas_id.filter(|id| !id.is_empty()) {
            let nas = self.nas_manager.get_nas_by_id(nas_id).await?;
            if nas.tenant != tenant_id {
                return Err(StorageError::InvalidVolumeRequest(format!(
                    "NAS {nas_id} belongs to tenant {}, not {tenant_id}",
                    nas.tenant
                )));
            }
            let mount_point = nas.mount_point.ok_or_else(|| {
                StorageError::InvalidVolumeRequest(format!(
                    "NAS {nas_id} is not mounted and cannot store sparse images"
                ))
            })?;
            (
                VolumeBackend::Nas {
                    nas_id: nas_id.to_string(),
                },
                self.create_sparse_volume_at(&mount_point, tenant_id, &volume_id, size_gib)?,
            )
        } else {
            (
                VolumeBackend::Local,
                self.create_raw_sparse_volume(tenant_id, &volume_id, size_gib)?,
            )
        };

        // 2. Format sparse backing file as LUKS2 and expose a dm-crypt mapper.
        let loop_dev = crypt::setup_loop_device(&backing_path)?;
        if let Err(e) =
            crypt::luks_format(std::path::Path::new(&loop_dev), &guard.key, &self.config).and_then(
                |_| crypt::luks_open(std::path::Path::new(&loop_dev), &dm_name, &guard.key),
            )
        {
            let _ = crypt::luks_close(&dm_name);
            let _ = crypt::teardown_loop_device(&loop_dev);
            let _ = std::fs::remove_file(&backing_path);
            return Err(e);
        }
        drop(guard);

        // 3. Create the volume record.
        let backend_label = backend.label();
        let record = VolumeRecord {
            id: volume_id.clone(),
            tenant_id: tenant_id.to_string(),
            name: name.to_string(),
            volume_type,
            size_gib,
            encrypted,
            backend,
            lock_to_state,
            state: VolumeState::Opened,
            dm_name: Some(dm_name.clone()),
            backing_path: backing_path.clone(),
            mount_path: None,
            attached_to: Vec::new(),
            tpm_handle: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        let mut store = self.store.write().await;
        if let Err(e) = store.insert_volume(record) {
            let _ = crypt::luks_close(&dm_name);
            let _ = crypt::teardown_loop_device(&loop_dev);
            let _ = std::fs::remove_file(&backing_path);
            return Err(e);
        }

        info!(
            volume_id = %volume_id,
            tenant_id,
            name,
            size_gib,
            encrypted,
            lock_to_state,
            backend = backend_label,
            "volume created"
        );

        Ok(volume_id)
    }

    /// Provision the raw sparse file used as a MicroVM disk backing store.
    ///
    /// Files are placed under:
    /// `/var/lib/katana/volumes/<tenant-id>/<volume-id>.img`
    pub fn create_raw_sparse_volume(
        &self,
        tenant_id: &str,
        volume_id: &str,
        size_gib: u64,
    ) -> Result<PathBuf> {
        validate_component("tenant_id", tenant_id)?;
        validate_component("volume_id", volume_id)?;
        if size_gib == 0 {
            return Err(StorageError::InvalidVolumeRequest(
                "size_gib must be greater than zero".into(),
            ));
        }

        let backing_path = self
            .config
            .tenant_data_dir
            .join(tenant_id)
            .join(format!("{volume_id}.img"));
        crypt::create_backing_file(&backing_path, size_gib)?;
        Ok(backing_path)
    }

    fn create_sparse_volume_at(
        &self,
        root: &std::path::Path,
        tenant_id: &str,
        volume_id: &str,
        size_gib: u64,
    ) -> Result<PathBuf> {
        validate_component("tenant_id", tenant_id)?;
        validate_component("volume_id", volume_id)?;
        if size_gib == 0 {
            return Err(StorageError::InvalidVolumeRequest(
                "size_gib must be greater than zero".into(),
            ));
        }

        let backing_path = root.join(tenant_id).join(format!("{volume_id}.img"));
        crypt::create_backing_file(&backing_path, size_gib)?;
        Ok(backing_path)
    }

    /// Open an encrypted volume and return the decrypted mapper path.
    pub async fn open_volume(&self, volume_id: &str) -> Result<PathBuf> {
        let (canonical_id, tenant_id, backing_path, dm_name, lock_to_state, encrypted) = {
            let store = self.store.read().await;
            let canonical_id = store.resolve_volume_id(volume_id)?;
            let vol = store.get_volume(&canonical_id)?;
            (
                canonical_id,
                vol.tenant_id.clone(),
                vol.backing_path.clone(),
                vol.dm_name
                    .clone()
                    .unwrap_or_else(|| dm_name(&vol.tenant_id, &vol.id)),
                vol.lock_to_state,
                vol.encrypted,
            )
        };

        if !encrypted {
            return Ok(backing_path);
        }

        let mapper_path = PathBuf::from(format!("/dev/mapper/{dm_name}"));
        if mapper_path.exists() {
            let mut store = self.store.write().await;
            let vol = store.get_volume_mut(&canonical_id)?;
            if vol.state == VolumeState::Closed {
                vol.state = VolumeState::Opened;
                vol.dm_name = Some(dm_name);
                vol.updated_at = Utc::now();
                store.save()?;
            }
            return Ok(mapper_path);
        }

        let guard = self.derive_volume_key(&tenant_id, &canonical_id, lock_to_state)?;
        let loop_dev = crypt::setup_loop_device(&backing_path)?;
        if let Err(e) = crypt::luks_open(std::path::Path::new(&loop_dev), &dm_name, &guard.key) {
            let _ = crypt::teardown_loop_device(&loop_dev);
            return Err(e);
        }
        drop(guard);

        let mut store = self.store.write().await;
        let vol = store.get_volume_mut(&canonical_id)?;
        vol.dm_name = Some(dm_name.clone());
        vol.state = VolumeState::Opened;
        vol.updated_at = Utc::now();
        store.save()?;

        Ok(mapper_path)
    }

    /// Open a sparse-image volume and return the host block device that should
    /// be passed to Kata. Encrypted volumes expose their dm-crypt mapper; plain
    /// image volumes expose the active loop device.
    pub async fn prepare_block_device(&self, volume_id: &str) -> Result<VolumeBlockDevice> {
        let canonical_id = {
            let store = self.store.read().await;
            store.resolve_volume_id(volume_id)?
        };

        let device_path = self.open_volume(&canonical_id).await?;

        let store = self.store.read().await;
        let vol = store.get_volume(&canonical_id)?;
        let mut loop_device = crypt::find_loop_device(&vol.backing_path)?;
        let device_path = if vol.encrypted {
            device_path
        } else if let Some(ref loop_device) = loop_device {
            PathBuf::from(loop_device)
        } else {
            let loop_dev = crypt::setup_loop_device(&vol.backing_path)?;
            loop_device = Some(loop_dev.clone());
            PathBuf::from(loop_dev)
        };

        Ok(VolumeBlockDevice {
            volume_id: vol.id.clone(),
            name: vol.name.clone(),
            backing_path: vol.backing_path.clone(),
            loop_device,
            device_path,
        })
    }

    /// Prepare the unlocked block device for Kata's guest-side ext4 mount.
    pub async fn prepare_block_filesystem(
        &self,
        volume_id: &str,
        workload_id: &str,
        device: PathBuf,
    ) -> Result<()> {
        let store = Arc::clone(&self.store);
        let volume_id = volume_id.to_owned();
        let workload_id = workload_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let store = store.blocking_write();
            let volume = store.get_volume(&volume_id)?;
            if volume.attached_to.as_slice() != [workload_id] {
                return Err(StorageError::InvalidVolumeRequest(format!(
                    "volume {volume_id} must be reserved by one workload to prepare its filesystem"
                )));
            }
            crypt::ensure_ext4(&device)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    /// Set ownership of a detached ext4 filesystem's root before passing its
    /// block device to the guest. Hold the attachment lock through unmount.
    pub async fn set_block_volume_owner(
        &self,
        volume_id: &str,
        workload_id: &str,
        device: PathBuf,
        uid: u32,
        gid: u32,
    ) -> Result<()> {
        let store = Arc::clone(&self.store);
        let volume_id = volume_id.to_owned();
        let workload_id = workload_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let store = store.blocking_write();
            let volume = store.get_volume(&volume_id)?;
            if volume.attached_to.as_slice() != [workload_id] {
                return Err(StorageError::InvalidVolumeRequest(format!(
                    "volume {volume_id} must be reserved by one workload to change its filesystem owner"
                )));
            }
            crypt::set_ext4_root_owner(&device, uid, gid)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    /// Close an encrypted volume mapper and detach its loop device.
    pub async fn close_volume(&self, volume_id: &str) -> Result<()> {
        let mut store = self.store.write().await;
        let canonical_id = store.resolve_volume_id(volume_id)?;
        let vol = store.get_volume_mut(&canonical_id)?;
        Self::close_volume_device(vol)?;
        store.save()
    }

    fn close_volume_device(vol: &mut VolumeRecord) -> Result<()> {
        if let Some(dm_name) = vol.dm_name.as_ref().filter(|_| vol.encrypted) {
            let mapper_path = PathBuf::from(format!("/dev/mapper/{dm_name}"));
            if mapper_path.exists() {
                crypt::luks_close(dm_name)?;
            }
        }
        if let Some(loop_dev) = crypt::find_loop_device(&vol.backing_path)? {
            crypt::teardown_loop_device(&loop_dev)?;
        }
        vol.state = VolumeState::Closed;
        vol.mount_path = None;
        vol.updated_at = Utc::now();
        Ok(())
    }

    /// Called after workload task teardown. Hold the attachment lock during
    /// mapper closure so concurrent metadata operations cannot race it.
    pub async fn close_unattached_volumes(&self) -> Result<()> {
        let mut store = self.store.write().await;
        let mut failure = None;
        for vol in store.volumes.values_mut() {
            if let Some(workload_id) = vol.attached_to.first() {
                failure.get_or_insert(StorageError::VolumeInUse {
                    volume_id: vol.id.clone(),
                    workload_id: workload_id.clone(),
                });
                continue;
            }
            if matches!(
                vol.state,
                VolumeState::Opened | VolumeState::Detached | VolumeState::Attached
            ) {
                match Self::close_volume_device(vol) {
                    Ok(()) => info!(volume_id = %vol.id, "volume closed for shutdown"),
                    Err(error) => {
                        warn!(volume_id = %vol.id, %error, "volume close failed during shutdown");
                        failure.get_or_insert(error);
                    }
                }
            }
        }
        store.save()?;
        failure.map_or(Ok(()), Err)
    }

    /// Delete a volume.
    pub async fn delete_volume(&self, volume_id: &str, force: bool) -> Result<()> {
        let (canonical_id, backing_path, tpm_handle) = {
            let store = self.store.read().await;
            let canonical_id = store.resolve_volume_id(volume_id)?;
            let vol = store.get_volume(&canonical_id)?;
            if !vol.attached_to.is_empty() && !force {
                return Err(StorageError::VolumeInUse {
                    volume_id: canonical_id,
                    workload_id: vol.attached_to[0].clone(),
                });
            }
            (canonical_id, vol.backing_path.clone(), vol.tpm_handle)
        };

        let _ = self.close_volume(&canonical_id).await;

        if let Some(handle) = tpm_handle {
            let _ = tpm::evict_handle(handle);
        }

        // Stop virtiofsd if running.
        let mut handles = self.virtiofsd_handles.write().await;
        if let Some(mut handle) = handles.remove(&canonical_id) {
            let _ = handle.stop().await;
        }
        drop(handles);

        match std::fs::remove_file(&backing_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(StorageError::StoreIo(format!(
                    "remove {}: {e}",
                    backing_path.display()
                )));
            }
        }

        // Remove metadata only after the backing file is gone.
        let mut store = self.store.write().await;
        let _record = store.remove_volume(&canonical_id)?;

        info!(volume_id = %canonical_id, "volume deleted");
        Ok(())
    }

    /// Attach a volume to a workload.
    pub async fn attach_volume(
        &self,
        volume_id: &str,
        workload_id: &str,
        mount_path: &str,
        read_only: bool,
    ) -> Result<()> {
        let store = self.store.write().await;
        let volume_id = store.resolve_volume_id(volume_id)?;
        let volume_id = volume_id.as_str();

        {
            let vol = store.get_volume(volume_id)?;

            match vol.state {
                VolumeState::Created
                | VolumeState::Opened
                | VolumeState::Detached
                | VolumeState::Closed => {}
                VolumeState::Attached => {
                    // Allow multiple attachments (shared volumes).
                    if vol.attached_to.contains(&workload_id.to_string()) {
                        return Ok(()); // Already attached.
                    }
                }
                _ => {
                    return Err(StorageError::InvalidState {
                        volume_id: volume_id.to_string(),
                        current_state: vol.state.to_string(),
                        action: "attach".to_string(),
                    });
                }
            }
        }

        let (vol_type, backing_path, encrypted) = {
            let vol = store.get_volume(volume_id)?;
            (vol.volume_type, vol.backing_path.clone(), vol.encrypted)
        };
        drop(store);

        if encrypted {
            let _ = self.open_volume(volume_id).await?;
        }

        let mut store = self.store.write().await;
        let volume_id = store.resolve_volume_id(volume_id)?;
        let volume_id = volume_id.as_str();

        // For file volumes, spawn virtiofsd.
        if vol_type == VolumeType::File {
            let shared_dir = backing_path.parent().unwrap_or(&backing_path);
            let handle = VirtiofsdHandle::spawn(shared_dir, volume_id, &self.config).await?;

            let mut handles = self.virtiofsd_handles.write().await;
            handles.insert(volume_id.to_string(), handle);
        }

        // Update record.
        let vol = store.get_volume_mut(volume_id)?;
        vol.attached_to.push(workload_id.to_string());
        vol.mount_path = Some(PathBuf::from(mount_path));
        vol.state = VolumeState::Attached;
        vol.updated_at = Utc::now();
        store.save()?;

        info!(
            volume_id,
            workload_id, mount_path, read_only, "volume attached"
        );

        Ok(())
    }

    /// Restore metadata for a task that is still running after an API restart.
    /// The guest already owns the device, so do not mount or format it again.
    pub async fn restore_volume_attachment(
        &self,
        volume_id: &str,
        workload_id: &str,
        mount_path: &str,
    ) -> Result<()> {
        let mut store = self.store.write().await;
        let vol = store.get_volume_mut(volume_id)?;
        if !vol.has_active_device()? {
            return Err(StorageError::InvalidState {
                volume_id: volume_id.to_owned(),
                current_state: vol.state.to_string(),
                action: "restore attachment without active device".into(),
            });
        }
        if !vol.attached_to.iter().any(|id| id == workload_id) {
            vol.attached_to.push(workload_id.to_owned());
        }
        vol.mount_path = Some(PathBuf::from(mount_path));
        vol.state = VolumeState::Attached;
        vol.updated_at = Utc::now();
        store.save()
    }

    /// Detach a volume from a workload.
    pub async fn detach_volume(&self, volume_id: &str, workload_id: &str) -> Result<()> {
        let mut store = self.store.write().await;

        let vol = store.get_volume_mut(volume_id)?;

        if !vol.attached_to.contains(&workload_id.to_string()) {
            return Err(StorageError::VolumeNotFound {
                volume_id: format!("{volume_id} not attached to {workload_id}"),
            });
        }

        vol.attached_to.retain(|w| w != workload_id);

        // Kata unmounts the guest destination during task teardown.
        if vol.attached_to.is_empty() {
            vol.mount_path = None;
            vol.state = VolumeState::Detached;

            // Stop virtiofsd if running.
            let mut handles = self.virtiofsd_handles.write().await;
            if let Some(mut handle) = handles.remove(volume_id) {
                let _ = handle.stop().await;
            }
        }

        vol.updated_at = Utc::now();
        store.save()?;

        info!(volume_id, workload_id, "volume detached");
        Ok(())
    }

    /// List volumes for a tenant.
    pub async fn list_volumes(&self, tenant_id: &str) -> Vec<VolumeRecord> {
        let store = self.store.read().await;
        store.list_volumes(tenant_id).into_iter().cloned().collect()
    }

    /// List all volumes across all tenants. Used by the controller reconciler.
    pub async fn list_all_volumes(&self) -> Vec<VolumeRecord> {
        let store = self.store.read().await;
        store.list_volumes("").into_iter().cloned().collect()
    }

    /// Mark an Opened or Attached volume as Detached when the backing device is
    /// no longer present. Called by the VolumeController reconciler.
    pub async fn mark_volume_detached(&self, volume_id: &str) {
        let mut store = self.store.write().await;
        if let Ok(vol) = store.get_volume_mut(volume_id) {
            if matches!(vol.state, VolumeState::Opened | VolumeState::Attached)
                && matches!(vol.has_active_device(), Ok(false))
            {
                vol.state = VolumeState::Detached;
                vol.attached_to.clear();
                vol.mount_path = None;
                vol.updated_at = chrono::Utc::now();
                let _ = store.save();
            }
        }
    }

    /// Get stats for a single volume.
    pub async fn get_volume_stats(&self, volume_id: &str) -> Result<VolumeRecord> {
        let store = self.store.read().await;
        let volume_id = store.resolve_volume_id(volume_id)?;
        store.get_volume(&volume_id).cloned()
    }

    // ── Snapshots ────────────────────────────────────────────────────────

    /// Create a snapshot of a volume.
    pub async fn create_snapshot(&self, volume_id: &str, name: &str) -> Result<String> {
        let volume_id = {
            let store = self.store.read().await;
            store.resolve_volume_id(volume_id)?
        };
        let volume_id = volume_id.as_str();

        let (dm_name, cow_path, cow_size) = {
            let store = self.store.read().await;
            let vol = store.get_volume(volume_id)?;

            let dm = vol
                .dm_name
                .clone()
                .ok_or_else(|| StorageError::InvalidState {
                    volume_id: volume_id.to_string(),
                    current_state: vol.state.to_string(),
                    action: "snapshot (no dm device)".to_string(),
                })?;

            let cow = vol
                .backing_path
                .parent()
                .unwrap_or(&vol.backing_path)
                .join(format!("{}.cow", Uuid::new_v4()));

            let size = std::cmp::max(vol.size_gib / 5, 1);

            (dm, cow, size)
        };

        let snapshot_id = Uuid::new_v4().to_string();
        let snap_dm_name = format!("{}snap-{}", self.config.dm_device_prefix, &snapshot_id[..8]);

        // Create the dm-snapshot.
        dm_snapshot::create_snapshot(&dm_name, &snap_dm_name, &cow_path, cow_size)?;

        // Record the snapshot.
        let record = SnapshotRecord {
            id: snapshot_id.clone(),
            volume_id: volume_id.to_string(),
            name: name.to_string(),
            cow_device: snap_dm_name,
            created_at: Utc::now(),
        };

        let mut store = self.store.write().await;
        store.insert_snapshot(record)?;

        info!(
            snapshot_id = %snapshot_id,
            volume_id,
            name,
            "snapshot created"
        );

        Ok(snapshot_id)
    }

    /// List snapshots for a tenant.
    pub async fn list_snapshots(&self, tenant_id: &str) -> Vec<crate::volume::SnapshotRecord> {
        let store = self.store.read().await;
        store
            .list_snapshots_for_tenant(tenant_id)
            .into_iter()
            .cloned()
            .collect()
    }

    /// Restore a snapshot — merges it back into the origin volume.
    pub async fn restore_snapshot(
        &self,
        snapshot_id: &str,
        new_volume_name: &str,
    ) -> Result<String> {
        let (origin_dm, snap_dm, origin_volume_id) = {
            let store = self.store.read().await;
            let snap = store.get_snapshot(snapshot_id)?;
            let vol = store.get_volume(&snap.volume_id)?;

            let origin = vol
                .dm_name
                .clone()
                .ok_or_else(|| StorageError::InvalidState {
                    volume_id: snap.volume_id.clone(),
                    current_state: vol.state.to_string(),
                    action: "restore snapshot (no dm device)".to_string(),
                })?;

            (origin, snap.cow_device.clone(), vol.id.clone())
        };

        // Merge the snapshot into the origin.
        dm_snapshot::merge_snapshot(&origin_dm, &snap_dm)?;

        // Remove the snapshot record.
        let mut store = self.store.write().await;
        store.remove_snapshot(snapshot_id)?;

        info!(snapshot_id, new_name = new_volume_name, "snapshot restored");

        Ok(origin_volume_id)
    }

    // ── Internal helpers ─────────────────────────────────────────────────

    // ── NAS operations ────────────────────────────────────────────────────

    /// Attach a NAS share for a tenant.
    pub async fn attach_nas(
        &self,
        tenant: &str,
        record: NasRecord,
    ) -> Result<nas::NasAttachResult> {
        self.nas_manager.attach_nas(tenant, record).await
    }

    /// Detach a NAS share.
    pub async fn detach_nas(&self, tenant: &str, name: &str) -> Result<()> {
        self.nas_manager.detach_nas(tenant, name).await
    }

    /// List NAS attachments.
    pub async fn list_nas(&self, tenant: Option<&str>) -> Vec<NasRecord> {
        self.nas_manager.list_nas(tenant).await
    }

    /// Get a NAS record by ID.
    pub async fn get_nas_by_id(&self, nas_id: &str) -> Result<NasRecord> {
        self.nas_manager.get_nas_by_id(nas_id).await
    }

    /// Store NAS credentials.
    pub async fn store_secret(
        &self,
        tenant: &str,
        secret_name: &str,
        username: &str,
        password: &str,
    ) -> Result<()> {
        self.nas_manager
            .store_secret(tenant, secret_name, username, password)
            .await
    }

    /// List secret names for a tenant.
    pub fn list_secrets(&self, tenant: &str) -> Vec<String> {
        self.nas_manager.list_secrets(tenant)
    }

    /// Delete a stored secret.
    pub async fn delete_secret(&self, tenant: &str, secret_name: &str) -> Result<()> {
        self.nas_manager.delete_secret(tenant, secret_name).await
    }

    // ── Internal helpers ─────────────────────────────────────────────────

    fn derive_volume_key(
        &self,
        tenant_id: &str,
        volume_id: &str,
        lock_to_state: bool,
    ) -> Result<KeyGuard> {
        if lock_to_state {
            let raw = state_lock::derive_state_locked_key(volume_id)?;
            info!(
                volume_id,
                "key derived from STATE UUID (lock_to_state=true)"
            );
            return Ok(KeyGuard::new(raw.to_vec()));
        }

        // Architecture hook for katana-secrets-backed volume keys: the stable
        // tenant/volume context is the secret material identity. Once the
        // secrets service exposes a local key-unseal API, this derivation point
        // can swap from deterministic KDF input to an unsealed tenant key.
        let material = format!("tenant={tenant_id};volume={volume_id};purpose=luks2");
        let key = blake3::derive_key(
            "katana-secrets:tenant-volume-luks2-passphrase:v1",
            material.as_bytes(),
        );
        info!(
            tenant_id,
            volume_id, "key derived from tenant volume context"
        );
        Ok(KeyGuard::new(key.to_vec()))
    }
}

/// Return the space allocated to the sparse volume backing file in GiB.
pub fn volume_used_gib(record: &crate::volume::VolumeRecord) -> u64 {
    use std::os::unix::fs::MetadataExt;

    record
        .backing_path
        .metadata()
        .map(|metadata| metadata.blocks() / (1024 * 1024 * 1024 / 512))
        .unwrap_or(0)
}

fn validate_component(field: &str, value: &str) -> Result<()> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\\')
        || value.as_bytes().contains(&0)
    {
        return Err(StorageError::InvalidVolumeRequest(format!(
            "{field} contains invalid path characters"
        )));
    }
    Ok(())
}

fn validate_volume_name(name: &str) -> Result<()> {
    validate_component("name", name)
}

fn dm_name(tenant_id: &str, volume_id: &str) -> String {
    let tenant_part: String = tenant_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    let volume_part: String = volume_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    format!("katana-tenant-{tenant_part}-vol-{volume_part}")
}
