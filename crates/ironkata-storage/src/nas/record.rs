#![deny(unsafe_code)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::error::{Result, StorageError};

// ── NAS types ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NasType {
    Nfs,
    Smb,
    Iscsi,
}

impl std::fmt::Display for NasType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Nfs => write!(f, "NFS"),
            Self::Smb => write!(f, "SMB"),
            Self::Iscsi => write!(f, "iSCSI"),
        }
    }
}

// ── NAS config variants ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NasConfig {
    Nfs(NfsConfig),
    Smb(SmbConfig),
    Iscsi(IscsiConfig),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NfsConfig {
    /// NFS server IP or hostname.
    pub server: String,
    /// Export path on the server (e.g. "/volume1/media").
    pub export: String,
    /// Mount path inside the VM.
    pub mount_path_in_vm: PathBuf,
    /// Mount options (e.g. "vers=4.1,sec=krb5").
    pub options: String,
    /// Whether to use Kerberos authentication.
    pub use_krb5: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmbConfig {
    /// SMB server IP or hostname.
    pub server: String,
    /// Share name (e.g. "backup").
    pub share: String,
    /// Mount path inside the VM.
    pub mount_path_in_vm: PathBuf,
    /// Windows/AD domain (optional).
    pub domain: Option<String>,
    /// Name of the sealed secret containing credentials.
    pub credentials_secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IscsiConfig {
    /// iSCSI target portal (e.g. "192.168.1.102:3260").
    pub portal: String,
    /// Target IQN.
    pub iqn: String,
    /// LUN number.
    pub lun: u32,
    /// Initiator name for this host.
    pub initiator_name: String,
    /// CHAP secret name (if auth required).
    pub credentials_secret: Option<String>,
}

// ── NAS state ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NasState {
    Disconnected,
    Connected {
        #[serde(with = "chrono::serde::ts_seconds")]
        since: DateTime<Utc>,
    },
    MountedOnHost {
        mount_point: PathBuf,
    },
    AttachedToVm {
        workload_id: String,
    },
    Failed(String),
}

impl std::fmt::Display for NasState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disconnected => write!(f, "Disconnected"),
            Self::Connected { .. } => write!(f, "Connected"),
            Self::MountedOnHost { .. } => write!(f, "MountedOnHost"),
            Self::AttachedToVm { workload_id } => write!(f, "AttachedToVm({workload_id})"),
            Self::Failed(e) => write!(f, "Failed: {e}"),
        }
    }
}

// ── NAS record ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NasRecord {
    /// Unique NAS attachment ID (UUID v4).
    pub id: String,
    /// Human-readable name.
    pub name: String,
    /// Tenant this NAS belongs to.
    pub tenant: String,
    /// NAS protocol type.
    pub nas_type: NasType,
    /// Type-specific configuration.
    pub config: NasConfig,
    /// Current state.
    pub state: NasState,
    /// Workload IDs this NAS is attached to.
    pub attached_to: Vec<String>,
    pub created_at: DateTime<Utc>,
    /// Host-side mount point (for NFS/SMB).
    pub mount_point: Option<PathBuf>,
}

// ── NAS store ────────────────────────────────────────────────────────────────

/// Persistent store for NAS records.
///
/// Records are keyed by `<tenant>/<name>` and persisted as individual JSON
/// files under `/var/lib/ironkata/tenants/<tenant>/nas/<name>.json`.
pub struct NasStore {
    data_dir: PathBuf,
    pub records: Arc<RwLock<HashMap<String, NasRecord>>>,
}

impl NasStore {
    /// Load all NAS records from disk.
    pub fn new(data_dir: PathBuf) -> Result<Self> {
        let mut records = HashMap::new();

        if data_dir.exists() {
            Self::load_all_records(&data_dir, &mut records)?;
        }

        Ok(Self {
            data_dir,
            records: Arc::new(RwLock::new(records)),
        })
    }

    /// Walk the data directory tree and load all NAS JSON files.
    fn load_all_records(
        data_dir: &PathBuf,
        records: &mut HashMap<String, NasRecord>,
    ) -> Result<()> {
        // Expect: data_dir/tenants/<tenant>/nas/<name>.json
        let tenants_dir = data_dir.join("tenants");
        if !tenants_dir.exists() {
            return Ok(());
        }

        let tenant_entries = std::fs::read_dir(&tenants_dir)?;
        for tenant_entry in tenant_entries {
            let tenant_entry = tenant_entry?;
            if !tenant_entry.file_type()?.is_dir() {
                continue;
            }

            let tenant_name = tenant_entry.file_name().to_string_lossy().to_string();
            let nas_dir = tenant_entry.path().join("nas");
            if !nas_dir.exists() {
                continue;
            }

            let nas_entries = std::fs::read_dir(&nas_dir)?;
            for nas_entry in nas_entries {
                let nas_entry = nas_entry?;
                let path = nas_entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }

                match std::fs::read_to_string(&path) {
                    Ok(data) => match serde_json::from_str::<NasRecord>(&data) {
                        Ok(record) => {
                            let key = format!("{}/{}", record.tenant, record.name);
                            info!(key = %key, "loaded NAS record");
                            records.insert(key, record);
                        }
                        Err(e) => {
                            warn!(
                                path = %path.display(),
                                error = %e,
                                "skipping corrupt NAS record"
                            );
                        }
                    },
                    Err(e) => {
                        warn!(
                            path = %path.display(),
                            tenant = %tenant_name,
                            error = %e,
                            "failed to read NAS record"
                        );
                    }
                }
            }
        }

        Ok(())
    }

    /// Persist a single NAS record to disk.
    fn persist_record(&self, record: &NasRecord) -> Result<()> {
        let dir = self
            .data_dir
            .join("tenants")
            .join(&record.tenant)
            .join("nas");
        std::fs::create_dir_all(&dir)?;

        let path = dir.join(format!("{}.json", record.name));
        let data = serde_json::to_string_pretty(record)?;
        std::fs::write(&path, data)?;
        Ok(())
    }

    /// Remove a NAS record file from disk.
    fn remove_record_file(&self, tenant: &str, name: &str) -> Result<()> {
        let path = self
            .data_dir
            .join("tenants")
            .join(tenant)
            .join("nas")
            .join(format!("{name}.json"));

        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }

    /// Insert a new NAS record.
    pub async fn insert(&self, record: NasRecord) -> Result<()> {
        let key = format!("{}/{}", record.tenant, record.name);

        let mut records = self.records.write().await;
        if records.contains_key(&key) {
            return Err(StorageError::NasAlreadyExists {
                tenant_id: record.tenant.clone(),
                name: record.name.clone(),
            });
        }

        self.persist_record(&record)?;
        info!(key = %key, id = %record.id, "NAS record inserted");
        records.insert(key, record);
        Ok(())
    }

    /// Update an existing NAS record.
    pub async fn update(&self, record: NasRecord) -> Result<()> {
        let key = format!("{}/{}", record.tenant, record.name);

        let mut records = self.records.write().await;
        if !records.contains_key(&key) {
            return Err(StorageError::NasNotFound {
                nas_id: key,
            });
        }

        self.persist_record(&record)?;
        records.insert(key, record);
        Ok(())
    }

    /// Remove a NAS record.
    pub async fn remove(&self, tenant: &str, name: &str) -> Result<NasRecord> {
        let key = format!("{tenant}/{name}");

        let mut records = self.records.write().await;
        let record = records.remove(&key).ok_or_else(|| StorageError::NasNotFound {
            nas_id: key.clone(),
        })?;

        self.remove_record_file(tenant, name)?;
        info!(key = %key, "NAS record removed");
        Ok(record)
    }

    /// Get a NAS record by tenant and name.
    pub async fn get(&self, tenant: &str, name: &str) -> Result<NasRecord> {
        let key = format!("{tenant}/{name}");
        let records = self.records.read().await;
        records
            .get(&key)
            .cloned()
            .ok_or_else(|| StorageError::NasNotFound {
                nas_id: key,
            })
    }

    /// Get a NAS record by ID.
    pub async fn get_by_id(&self, nas_id: &str) -> Result<NasRecord> {
        let records = self.records.read().await;
        records
            .values()
            .find(|r| r.id == nas_id)
            .cloned()
            .ok_or_else(|| StorageError::NasNotFound {
                nas_id: nas_id.to_string(),
            })
    }

    /// List NAS records for a tenant (None = all tenants).
    pub async fn list_by_tenant(&self, tenant: Option<&str>) -> Vec<NasRecord> {
        let records = self.records.read().await;
        records
            .values()
            .filter(|r| tenant.map_or(true, |t| r.tenant == t))
            .cloned()
            .collect()
    }
}
