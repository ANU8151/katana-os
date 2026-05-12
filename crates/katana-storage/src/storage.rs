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
use crate::volume::{SnapshotRecord, VolumeRecord, VolumeState, VolumeStore, VolumeType};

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

        let stale_ids: Vec<String> = store
            .volumes
            .values()
            .filter(|v| matches!(v.state, VolumeState::Opened | VolumeState::Attached))
            .map(|v| v.id.clone())
            .collect();

        for vol_id in stale_ids {
            if let Some(vol) = store.volumes.get_mut(&vol_id) {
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
    pub async fn create_volume(
        &self,
        tenant_id: &str,
        name: &str,
        size_gib: u64,
        volume_type: VolumeType,
        encrypted: bool,
        lock_to_state: bool,
    ) -> Result<String> {
        validate_component("tenant_id", tenant_id)?;
        validate_volume_name(name)?;
        if size_gib == 0 {
            return Err(StorageError::InvalidVolumeRequest(
                "size_gib must be greater than zero".into(),
            ));
        }

        let volume_id = Uuid::new_v4().to_string();
        let dm_name = format!("{}{}", self.config.dm_device_prefix, &volume_id[..8]);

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

        // 1. Create the sparse backing file.
        let backing_path = self.create_raw_sparse_volume(tenant_id, &volume_id, size_gib)?;

        // 2. If encrypted, generate key, format LUKS, optionally seal to TPM.
        let mut tpm_handle = None;

        if encrypted {
            let key_size_bytes = (self.config.luks_key_bits / 8) as usize;

            // For state-locked volumes derive the key from the STATE UUID.
            // The key is never stored — it is re-derived on each open.
            let guard = if lock_to_state {
                let raw = state_lock::derive_state_locked_key(&volume_id)?;
                KeyGuard::new(raw.to_vec())
            } else {
                KeyGuard::new(crypt::generate_key(key_size_bytes)?)
            };

            // Format with LUKS2.
            crypt::luks_format(&backing_path, &guard.key, &self.config)?;

            // Seal key to TPM if not state-locked and TPM is available.
            if !lock_to_state && self.config.tpm_enabled && tpm::is_tpm_available() {
                let handle = self.next_tpm_handle().await;
                tpm::seal_key(&guard.key, handle)?;
                tpm_handle = Some(handle);
                info!(volume_id = %volume_id, handle, "key sealed to TPM2");
            }

            if lock_to_state {
                info!(volume_id = %volume_id, "key derived from STATE UUID (lock_to_state=true)");
            }

            // Open the LUKS volume.
            crypt::luks_open(&backing_path, &dm_name, &guard.key)?;

            // Create filesystem.
            crypt::mkfs(&dm_name)?;

            // Key is zeroized on guard drop.
            drop(guard);
        }

        // 3. Create the volume record.
        let record = VolumeRecord {
            id: volume_id.clone(),
            tenant_id: tenant_id.to_string(),
            name: name.to_string(),
            volume_type,
            size_gib,
            encrypted,
            lock_to_state,
            state: if encrypted {
                VolumeState::Opened
            } else {
                VolumeState::Created
            },
            dm_name: if encrypted { Some(dm_name) } else { None },
            backing_path: backing_path.clone(),
            mount_path: None,
            attached_to: Vec::new(),
            tpm_handle,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        let mut store = self.store.write().await;
        if let Err(e) = store.insert_volume(record) {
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

    /// Delete a volume.
    pub async fn delete_volume(&self, volume_id: &str, force: bool) -> Result<()> {
        let mut store = self.store.write().await;
        let volume_id = store.resolve_volume_id(volume_id)?;
        let volume_id = volume_id.as_str();

        {
            let vol = store.get_volume(volume_id)?;

            // Check if attached.
            if !vol.attached_to.is_empty() && !force {
                return Err(StorageError::VolumeInUse {
                    volume_id: volume_id.to_string(),
                    workload_id: vol.attached_to[0].clone(),
                });
            }
        }

        // Close dm device if open.
        {
            let vol = store.get_volume(volume_id)?;
            if let Some(ref dm_name) = vol.dm_name {
                if matches!(
                    vol.state,
                    VolumeState::Opened | VolumeState::Attached | VolumeState::Detached
                ) {
                    // Unmount if mounted.
                    if let Some(ref mount_path) = vol.mount_path {
                        let _ = crypt::umount(mount_path);
                    }
                    let _ = crypt::luks_close(dm_name);
                }
            }
        }

        // Evict TPM handle if present.
        {
            let vol = store.get_volume(volume_id)?;
            if let Some(handle) = vol.tpm_handle {
                let _ = tpm::evict_handle(handle);
            }
        }

        // Stop virtiofsd if running.
        let mut handles = self.virtiofsd_handles.write().await;
        if let Some(mut handle) = handles.remove(volume_id) {
            let _ = handle.stop().await;
        }
        drop(handles);

        let backing_path = store.get_volume(volume_id)?.backing_path.clone();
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
        let _record = store.remove_volume(volume_id)?;

        info!(volume_id, "volume deleted");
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
        let mut store = self.store.write().await;
        let volume_id = store.resolve_volume_id(volume_id)?;
        let volume_id = volume_id.as_str();

        {
            let vol = store.get_volume(volume_id)?;

            match vol.state {
                VolumeState::Created | VolumeState::Opened | VolumeState::Detached => {}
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

        // For block volumes, mount the dm device.
        let vol = store.get_volume(volume_id)?;
        if vol.volume_type == VolumeType::Block {
            if let Some(ref dm_name) = vol.dm_name {
                let mp = std::path::PathBuf::from(mount_path);
                crypt::mount_volume(dm_name, &mp)?;
            }
        }

        // For file volumes, spawn virtiofsd.
        if vol.volume_type == VolumeType::File {
            let shared_dir = vol.backing_path.parent().unwrap_or(&vol.backing_path);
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

        // If no more attachments, unmount and transition to Detached.
        if vol.attached_to.is_empty() {
            if let Some(ref mount_path) = vol.mount_path {
                let _ = crypt::umount(mount_path);
            }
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
            if matches!(vol.state, VolumeState::Opened | VolumeState::Attached) {
                vol.state = VolumeState::Detached;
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

    /// Get the next available TPM handle.
    async fn next_tpm_handle(&self) -> u32 {
        let store = self.store.read().await;
        let max_handle = store
            .volumes
            .values()
            .filter_map(|v| v.tpm_handle)
            .max()
            .unwrap_or(self.config.tpm_handle_base.saturating_sub(1));

        max_handle + 1
    }
}

/// Return the used GiB for a volume by querying the mounted filesystem via statvfs.
///
/// Returns 0 when the volume is not mounted or the stat call fails.
pub fn volume_used_gib(record: &crate::volume::VolumeRecord) -> u64 {
    let Some(ref mount_path) = record.mount_path else {
        return 0;
    };
    nix::sys::statvfs::statvfs(mount_path.as_os_str())
        .map(|stat| {
            let used_blocks = stat.blocks().saturating_sub(stat.blocks_free());
            let bytes = used_blocks.saturating_mul(stat.block_size());
            bytes / (1024 * 1024 * 1024)
        })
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
