#![deny(unsafe_code)]

pub mod iscsi;
pub mod nfs;
pub mod record;
pub mod secret;
pub mod smb;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use tokio::sync::{broadcast, RwLock};
use tracing::{info, warn};
use zeroize::Zeroize;

use crate::config::StorageConfig;
use crate::error::{Result, StorageError};
use crate::virtiofsd::VirtiofsdHandle;

use record::{
    IscsiConfig, NasConfig, NasRecord, NasState, NasStore, NasType, NfsConfig, SmbConfig,
};
use secret::{NasCredentials, SecretStore};

// ── NAS events ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub enum NasEvent {
    Attached {
        tenant: String,
        name: String,
        nas_type: NasType,
    },
    Detached {
        tenant: String,
        name: String,
    },
    Failed {
        tenant: String,
        name: String,
        reason: String,
    },
}

// ── NAS attach result ────────────────────────────────────────────────────────

/// Result of attaching a NAS — either a virtio-fs socket or a block device.
pub enum NasAttachResult {
    /// NFS or SMB shared into VM via virtiofsd.
    SharedFs { socket_path: PathBuf },
    /// iSCSI block device passed directly to VM.
    BlockDevice { path: PathBuf },
}

// ── NasManager ───────────────────────────────────────────────────────────────

pub struct NasManager {
    store: NasStore,
    secret_store: SecretStore,
    config: StorageConfig,
    event_tx: broadcast::Sender<NasEvent>,
    /// Running virtiofsd handles for NFS/SMB mounts (keyed by "tenant/name").
    virtiofsd_handles: Arc<RwLock<HashMap<String, VirtiofsdHandle>>>,
}

impl NasManager {
    /// Create and initialize the NAS manager.
    ///
    /// Loads the NAS store and secret store, then reconciles stale mounts
    /// from a previous boot.
    pub async fn new(config: StorageConfig) -> Result<Self> {
        let data_dir = config.tenant_data_dir.clone();

        let store = NasStore::new(data_dir.clone())?;
        let secret_store = SecretStore::new(data_dir);

        let (event_tx, _) = broadcast::channel(64);

        let mgr = Self {
            store,
            secret_store,
            config,
            event_tx,
            virtiofsd_handles: Arc::new(RwLock::new(HashMap::new())),
        };

        // Reconcile on startup (non-destructive).
        mgr.reconcile().await;

        Ok(mgr)
    }

    /// Attach a NAS share for a tenant.
    pub async fn attach_nas(
        &self,
        tenant: &str,
        mut record: NasRecord,
    ) -> Result<NasAttachResult> {
        // Verify tenant ownership.
        if record.tenant != tenant {
            return Err(StorageError::NasNotFound {
                nas_id: format!(
                    "tenant mismatch: record.tenant={} != {tenant}",
                    record.tenant
                ),
            });
        }

        let result = match &record.config {
            NasConfig::Nfs(nfs_cfg) => self.attach_nfs(tenant, &record.name, nfs_cfg).await,
            NasConfig::Smb(smb_cfg) => self.attach_smb(tenant, &record.name, smb_cfg).await,
            NasConfig::Iscsi(iscsi_cfg) => {
                self.attach_iscsi(tenant, &record.name, iscsi_cfg).await
            }
        };

        match result {
            Ok(attach_result) => {
                // Update record state.
                match &attach_result {
                    NasAttachResult::SharedFs { socket_path: _ } => {
                        let mp = match &record.config {
                            NasConfig::Nfs(_) => nfs::nfs_host_mount_point(tenant, &record.name),
                            NasConfig::Smb(_) => smb::smb_host_mount_point(tenant, &record.name),
                            _ => PathBuf::new(),
                        };
                        record.mount_point = Some(mp);
                        record.state = NasState::MountedOnHost {
                            mount_point: record.mount_point.clone().unwrap_or_default(),
                        };
                    }
                    NasAttachResult::BlockDevice { path } => {
                        record.state = NasState::Connected { since: Utc::now() };
                        record.mount_point = Some(path.clone());
                    }
                }

                self.store.insert(record.clone()).await?;

                let _ = self.event_tx.send(NasEvent::Attached {
                    tenant: tenant.to_string(),
                    name: record.name.clone(),
                    nas_type: record.nas_type,
                });

                Ok(attach_result)
            }
            Err(e) => {
                record.state = NasState::Failed(e.to_string());
                // Best-effort persist the failed state.
                let _ = self.store.insert(record.clone()).await;

                let _ = self.event_tx.send(NasEvent::Failed {
                    tenant: tenant.to_string(),
                    name: record.name.clone(),
                    reason: e.to_string(),
                });

                Err(e)
            }
        }
    }

    /// Detach a NAS share.
    pub async fn detach_nas(&self, tenant: &str, name: &str) -> Result<()> {
        let record = self.store.get(tenant, name).await?;
        let key = format!("{tenant}/{name}");

        match &record.config {
            NasConfig::Nfs(_) | NasConfig::Smb(_) => {
                // Stop virtiofsd if running.
                let mut handles = self.virtiofsd_handles.write().await;
                if let Some(mut handle) = handles.remove(&key) {
                    let _ = handle.stop().await;
                }

                // Unmount host mount point.
                if let Some(ref mp) = record.mount_point {
                    match &record.config {
                        NasConfig::Nfs(_) => {
                            let _ = nfs::unmount_nfs(mp).await;
                        }
                        NasConfig::Smb(_) => {
                            let _ = smb::unmount_smb(mp).await;
                        }
                        _ => {}
                    }
                }
            }
            NasConfig::Iscsi(iscsi_cfg) => {
                let _ = iscsi::iscsi_logout(iscsi_cfg).await;
            }
        }

        self.store.remove(tenant, name).await?;

        let _ = self.event_tx.send(NasEvent::Detached {
            tenant: tenant.to_string(),
            name: name.to_string(),
        });

        info!(tenant, name, "NAS detached");
        Ok(())
    }

    /// List NAS attachments.
    pub async fn list_nas(&self, tenant: Option<&str>) -> Vec<NasRecord> {
        self.store.list_by_tenant(tenant).await
    }

    /// Get a NAS record by ID.
    pub async fn get_nas_by_id(&self, nas_id: &str) -> Result<NasRecord> {
        self.store.get_by_id(nas_id).await
    }

    /// Store NAS credentials (sealed to TPM).
    pub async fn store_secret(
        &self,
        tenant: &str,
        secret_name: &str,
        username: &str,
        password: &str,
    ) -> Result<()> {
        let creds = NasCredentials {
            username: username.to_string(),
            password: password.to_string(),
        };

        self.secret_store
            .store_credentials(secret_name, tenant, &creds, &self.config)
            .await?;

        // Creds are zeroized on drop (ZeroizeOnDrop derive).
        Ok(())
    }

    /// List secret names for a tenant.
    pub fn list_secrets(&self, tenant: &str) -> Vec<String> {
        self.secret_store.list_secrets(tenant)
    }

    /// Delete a stored secret.
    pub async fn delete_secret(&self, tenant: &str, secret_name: &str) -> Result<()> {
        self.secret_store
            .delete_secret(secret_name, tenant, &self.config)
            .await
    }

    /// Subscribe to NAS events.
    pub fn subscribe(&self) -> broadcast::Receiver<NasEvent> {
        self.event_tx.subscribe()
    }

    /// Reconcile NAS state after a reboot.
    ///
    /// Non-destructive: logs failures but never crashes.
    async fn reconcile(&self) {
        let records = self.store.records.read().await;

        for (key, record) in records.iter() {
            match &record.state {
                NasState::MountedOnHost { mount_point } => {
                    // Verify mount is actually active via statfs.
                    match nix::sys::statfs::statfs(mount_point.as_path()) {
                        Ok(_) => {
                            info!(key = %key, "NAS mount still active after reboot");
                        }
                        Err(_) => {
                            warn!(
                                key = %key,
                                mount = %mount_point.display(),
                                "NAS mount not active after reboot, will need re-attach"
                            );
                        }
                    }
                }
                NasState::AttachedToVm { workload_id } => {
                    warn!(
                        key = %key,
                        workload_id,
                        "NAS was attached to VM before reboot — workload must re-attach"
                    );
                }
                NasState::Connected { .. } => {
                    // iSCSI sessions may have survived a reboot; verify device exists.
                    if let NasConfig::Iscsi(iscsi_cfg) = &record.config {
                        if iscsi::find_iscsi_device(&iscsi_cfg.iqn, iscsi_cfg.lun).is_some() {
                            info!(
                                key = %key,
                                iqn = %iscsi_cfg.iqn,
                                "iSCSI device still present after reboot"
                            );
                        } else {
                            warn!(
                                key = %key,
                                iqn = %iscsi_cfg.iqn,
                                "iSCSI device not found after reboot"
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // ── Internal attach helpers ──────────────────────────────────────────

    async fn attach_nfs(
        &self,
        tenant: &str,
        name: &str,
        nfs_cfg: &NfsConfig,
    ) -> Result<NasAttachResult> {
        let mount_point = nfs::nfs_host_mount_point(tenant, name);

        // 1. Mount NFS on the host.
        nfs::mount_nfs(nfs_cfg, tenant, &mount_point).await?;

        // 2. Start virtiofsd to share into VM.
        let handle = nfs::share_nfs_into_vm(
            &mount_point,
            &format!("{tenant}-{name}"),
            &self.config,
        )
        .await?;

        let socket_path = handle.socket_path.clone();

        // Store the handle.
        let key = format!("{tenant}/{name}");
        let mut handles = self.virtiofsd_handles.write().await;
        handles.insert(key, handle);

        Ok(NasAttachResult::SharedFs { socket_path })
    }

    async fn attach_smb(
        &self,
        tenant: &str,
        name: &str,
        smb_cfg: &SmbConfig,
    ) -> Result<NasAttachResult> {
        let mount_point = smb::smb_host_mount_point(tenant, name);

        // 1. Load credentials.
        let mut creds = self
            .secret_store
            .load_credentials(&smb_cfg.credentials_secret, tenant, &self.config)
            .await?;

        // 2. Mount SMB on the host.
        smb::mount_smb(smb_cfg, &creds, tenant, &mount_point).await?;

        // 3. Zeroize credentials immediately.
        creds.zeroize();

        // 4. Start virtiofsd to share into VM.
        let handle = smb::share_smb_into_vm(
            &mount_point,
            &format!("{tenant}-{name}"),
            &self.config,
        )
        .await?;

        let socket_path = handle.socket_path.clone();

        let key = format!("{tenant}/{name}");
        let mut handles = self.virtiofsd_handles.write().await;
        handles.insert(key, handle);

        Ok(NasAttachResult::SharedFs { socket_path })
    }

    async fn attach_iscsi(
        &self,
        tenant: &str,
        name: &str,
        iscsi_cfg: &IscsiConfig,
    ) -> Result<NasAttachResult> {
        // 1. Load CHAP credentials if needed.
        let mut creds = if let Some(ref secret_name) = iscsi_cfg.credentials_secret {
            let c = self
                .secret_store
                .load_credentials(secret_name, tenant, &self.config)
                .await?;
            Some(c)
        } else {
            None
        };

        // 2. Login to iSCSI target.
        let block_device = iscsi::iscsi_login(iscsi_cfg, creds.as_ref()).await?;

        // 3. Zeroize credentials.
        if let Some(ref mut c) = creds {
            c.zeroize();
        }

        // 4. Verify device path via find_iscsi_device.
        let _device = iscsi::attach_iscsi_to_vm(&block_device).await?;

        info!(
            tenant,
            name,
            device = %block_device.display(),
            "iSCSI block device ready"
        );

        Ok(NasAttachResult::BlockDevice {
            path: block_device,
        })
    }
}
