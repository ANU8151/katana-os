use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use ipnet::Ipv4Net;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;

use crate::error::{TenantError, TenantResult};

/// Health state of a tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TenantHealth {
    Healthy,
    Degraded,
    Failed,
}

/// Persistent record for a single tenant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenantRecord {
    pub id: Uuid,
    pub name: String,
    pub subnet: Ipv4Net,
    pub vni: u32,
    pub netns_name: String,
    pub ca_fingerprint: String,
    pub created_at: DateTime<Utc>,
    pub health: TenantHealth,
    pub max_vcpus: u32,
    pub max_memory_mb: u64,
    pub max_storage_gib: u64,
}

/// JSON-backed persistent tenant store.
pub struct TenantStore {
    state_dir: PathBuf,
    tenants: HashMap<Uuid, TenantRecord>,
}

impl TenantStore {
    /// Load existing tenant records from disk.
    pub fn load(state_dir: &Path) -> TenantResult<Self> {
        let mut tenants = HashMap::new();

        if state_dir.exists() {
            let entries = std::fs::read_dir(state_dir).map_err(TenantError::Io)?;

            for entry in entries {
                let entry = entry.map_err(TenantError::Io)?;
                let path = entry.path();

                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }

                match Self::load_record(&path) {
                    Ok(record) => {
                        info!(tenant_id = %record.id, name = %record.name, "loaded tenant record");
                        tenants.insert(record.id, record);
                    }
                    Err(e) => {
                        warn!(path = %path.display(), error = %e, "skipping corrupt tenant record");
                    }
                }
            }
        } else {
            std::fs::create_dir_all(state_dir).map_err(TenantError::Io)?;
        }

        info!(count = tenants.len(), "tenant store loaded");

        Ok(Self {
            state_dir: state_dir.to_path_buf(),
            tenants,
        })
    }

    fn load_record(path: &Path) -> TenantResult<TenantRecord> {
        let data = std::fs::read_to_string(path).map_err(TenantError::Io)?;
        serde_json::from_str(&data).map_err(|e| TenantError::Store {
            message: format!("deserialize {}: {e}", path.display()),
        })
    }

    /// Persist a tenant record to disk.
    pub fn insert(&mut self, record: TenantRecord) -> TenantResult<()> {
        let path = self.record_path(record.id);
        let data = serde_json::to_string_pretty(&record).map_err(|e| TenantError::Store {
            message: format!("serialize {}: {e}", record.id),
        })?;

        std::fs::write(&path, data).map_err(TenantError::Io)?;
        self.tenants.insert(record.id, record);
        Ok(())
    }

    /// Remove a tenant record from memory and disk.
    pub fn remove(&mut self, id: Uuid) -> TenantResult<TenantRecord> {
        self.get(id)?;
        match std::fs::remove_file(self.record_path(id)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        self.tenants
            .remove(&id)
            .ok_or(TenantError::NotFound { id: id.to_string() })
    }

    /// Get a tenant record by ID.
    pub fn get(&self, id: Uuid) -> TenantResult<&TenantRecord> {
        self.tenants
            .get(&id)
            .ok_or(TenantError::NotFound { id: id.to_string() })
    }

    /// Get a mutable reference to a tenant record.
    pub fn get_mut(&mut self, id: Uuid) -> TenantResult<&mut TenantRecord> {
        self.tenants
            .get_mut(&id)
            .ok_or(TenantError::NotFound { id: id.to_string() })
    }

    /// Get a tenant record by name.
    pub fn get_by_name(&self, name: &str) -> TenantResult<&TenantRecord> {
        self.tenants
            .values()
            .find(|r| r.name == name)
            .ok_or(TenantError::NotFound {
                id: name.to_string(),
            })
    }

    /// List all tenant records.
    pub fn list(&self) -> Vec<&TenantRecord> {
        self.tenants.values().collect()
    }

    /// Check if a tenant name is already taken.
    pub fn name_exists(&self, name: &str) -> bool {
        self.tenants.values().any(|r| r.name == name)
    }

    /// Return the number of tenants.
    pub fn count(&self) -> usize {
        self.tenants.len()
    }

    /// Return all allocated VNIs.
    pub fn allocated_vnis(&self) -> Vec<u32> {
        self.tenants.values().map(|r| r.vni).collect()
    }

    /// Return all allocated subnets.
    pub fn allocated_subnets(&self) -> Vec<Ipv4Net> {
        self.tenants.values().map(|r| r.subnet).collect()
    }

    /// Update a record on disk after in-memory mutation.
    pub fn persist(&self, id: Uuid) -> TenantResult<()> {
        let record = self
            .tenants
            .get(&id)
            .ok_or(TenantError::NotFound { id: id.to_string() })?;

        let path = self.record_path(id);
        let data = serde_json::to_string_pretty(record).map_err(|e| TenantError::Store {
            message: format!("serialize {id}: {e}"),
        })?;

        std::fs::write(&path, data).map_err(TenantError::Io)?;
        Ok(())
    }

    fn record_path(&self, id: Uuid) -> PathBuf {
        self.state_dir.join(format!("{id}.json"))
    }
}
