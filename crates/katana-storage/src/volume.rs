#![deny(unsafe_code)]

use std::collections::HashMap;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::error::{Result, StorageError};

// ── Types ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeType {
    Block,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeState {
    /// Volume record created, backing store not yet provisioned.
    Created,
    /// LUKS formatted and opened (dm device active).
    Opened,
    /// Attached to a workload.
    Attached,
    /// Detached but dm device still open.
    Detached,
    /// Volume fully closed — dm device removed.
    Closed,
    /// Marked for deletion.
    Deleting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[derive(Default)]
pub enum VolumeBackend {
    #[default]
    Local,
    Nas {
        nas_id: String,
    },
}

impl VolumeBackend {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Nas { .. } => "nas",
        }
    }

    pub fn nas_id(&self) -> Option<&str> {
        match self {
            Self::Local => None,
            Self::Nas { nas_id } => Some(nas_id),
        }
    }
}

impl std::fmt::Display for VolumeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Created => write!(f, "Created"),
            Self::Opened => write!(f, "Opened"),
            Self::Attached => write!(f, "Attached"),
            Self::Detached => write!(f, "Detached"),
            Self::Closed => write!(f, "Closed"),
            Self::Deleting => write!(f, "Deleting"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeRecord {
    pub id: String,
    pub tenant_id: String,
    pub name: String,
    pub volume_type: VolumeType,
    pub size_gib: u64,
    pub encrypted: bool,
    #[serde(default)]
    pub backend: VolumeBackend,
    /// Key is derived from STATE partition UUID rather than stored/TPM-sealed.
    #[serde(default)]
    pub lock_to_state: bool,
    pub state: VolumeState,
    pub dm_name: Option<String>,
    pub backing_path: PathBuf,
    /// Workload guest destination recorded by the attachment.
    pub mount_path: Option<PathBuf>,
    pub attached_to: Vec<String>,
    pub tpm_handle: Option<u32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl VolumeRecord {
    /// Kernel block devices can survive an API restart within the same boot.
    pub fn has_active_device(&self) -> Result<bool> {
        if self.encrypted {
            return Ok(self
                .dm_name
                .as_ref()
                .is_some_and(|name| PathBuf::from(format!("/dev/mapper/{name}")).exists()));
        }
        Ok(crate::crypt::find_loop_device(&self.backing_path)?.is_some())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotRecord {
    pub id: String,
    pub volume_id: String,
    pub name: String,
    pub cow_device: String,
    pub created_at: DateTime<Utc>,
}

// ── VolumeStore ──────────────────────────────────────────────────────────────

/// Persistent JSON store for volume and snapshot metadata.
#[derive(Debug, Serialize, Deserialize)]
pub struct VolumeStore {
    pub volumes: HashMap<String, VolumeRecord>,
    pub snapshots: HashMap<String, SnapshotRecord>,
    #[serde(skip)]
    state_file: PathBuf,
}

impl VolumeStore {
    /// Load or create a volume store from disk.
    pub fn load(state_file: PathBuf) -> Result<Self> {
        if state_file.exists() {
            let data = std::fs::read_to_string(&state_file)?;
            let mut store: VolumeStore = serde_json::from_str(&data)?;
            store.state_file = state_file;
            Ok(store)
        } else {
            Ok(Self {
                volumes: HashMap::new(),
                snapshots: HashMap::new(),
                state_file,
            })
        }
    }

    /// Persist the store to disk.
    pub fn save(&self) -> Result<()> {
        if let Some(parent) = self.state_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_string_pretty(self)?;
        std::fs::write(&self.state_file, data)?;
        Ok(())
    }

    /// Insert a new volume record.
    pub fn insert_volume(&mut self, record: VolumeRecord) -> Result<()> {
        // Check for duplicate name within tenant.
        for existing in self.volumes.values() {
            if existing.tenant_id == record.tenant_id && existing.name == record.name {
                return Err(StorageError::VolumeAlreadyExists {
                    tenant_id: record.tenant_id.clone(),
                    name: record.name.clone(),
                });
            }
        }

        info!(volume_id = %record.id, name = %record.name, "volume record created");
        self.volumes.insert(record.id.clone(), record);
        self.save()
    }

    /// Resolve a volume_id that may be a UUID or a name (within any tenant).
    /// Returns the canonical UUID string.
    pub fn resolve_volume_id(&self, id_or_name: &str) -> Result<String> {
        // Fast path: exact UUID match.
        if self.volumes.contains_key(id_or_name) {
            return Ok(id_or_name.to_string());
        }
        // Fallback: match by name.
        self.volumes
            .values()
            .find(|v| v.name == id_or_name)
            .map(|v| v.id.clone())
            .ok_or_else(|| StorageError::VolumeNotFound {
                volume_id: id_or_name.to_string(),
            })
    }

    /// Get a volume by ID.
    pub fn get_volume(&self, volume_id: &str) -> Result<&VolumeRecord> {
        self.volumes
            .get(volume_id)
            .ok_or_else(|| StorageError::VolumeNotFound {
                volume_id: volume_id.to_string(),
            })
    }

    /// Get a mutable volume by ID.
    pub fn get_volume_mut(&mut self, volume_id: &str) -> Result<&mut VolumeRecord> {
        self.volumes
            .get_mut(volume_id)
            .ok_or_else(|| StorageError::VolumeNotFound {
                volume_id: volume_id.to_string(),
            })
    }

    /// Remove a volume record.
    pub fn remove_volume(&mut self, volume_id: &str) -> Result<VolumeRecord> {
        let record =
            self.volumes
                .remove(volume_id)
                .ok_or_else(|| StorageError::VolumeNotFound {
                    volume_id: volume_id.to_string(),
                })?;

        // Also remove associated snapshots.
        self.snapshots.retain(|_, snap| snap.volume_id != volume_id);

        self.save()?;
        Ok(record)
    }

    /// List volumes for a tenant (empty string = all tenants).
    pub fn list_volumes(&self, tenant_id: &str) -> Vec<&VolumeRecord> {
        self.volumes
            .values()
            .filter(|v| tenant_id.is_empty() || v.tenant_id == tenant_id)
            .collect()
    }

    /// Insert a snapshot record.
    pub fn insert_snapshot(&mut self, record: SnapshotRecord) -> Result<()> {
        info!(snapshot_id = %record.id, volume_id = %record.volume_id, "snapshot record created");
        self.snapshots.insert(record.id.clone(), record);
        self.save()
    }

    /// Get a snapshot by ID.
    pub fn get_snapshot(&self, snapshot_id: &str) -> Result<&SnapshotRecord> {
        self.snapshots
            .get(snapshot_id)
            .ok_or_else(|| StorageError::SnapshotNotFound {
                snapshot_id: snapshot_id.to_string(),
            })
    }

    /// List all snapshots, optionally filtered by tenant volumes.
    pub fn list_snapshots_for_tenant(&self, tenant_id: &str) -> Vec<&SnapshotRecord> {
        let tenant_volume_ids: std::collections::HashSet<&str> = self
            .volumes
            .values()
            .filter(|v| v.tenant_id == tenant_id)
            .map(|v| v.id.as_str())
            .collect();
        self.snapshots
            .values()
            .filter(|s| tenant_volume_ids.contains(s.volume_id.as_str()))
            .collect()
    }

    /// Remove a snapshot record.
    pub fn remove_snapshot(&mut self, snapshot_id: &str) -> Result<SnapshotRecord> {
        self.snapshots
            .remove(snapshot_id)
            .ok_or_else(|| StorageError::SnapshotNotFound {
                snapshot_id: snapshot_id.to_string(),
            })
    }

    /// Update state and persist.
    pub fn update_volume_state(&mut self, volume_id: &str, new_state: VolumeState) -> Result<()> {
        let vol = self.get_volume_mut(volume_id)?;
        vol.state = new_state;
        vol.updated_at = Utc::now();
        self.save()
    }
}
