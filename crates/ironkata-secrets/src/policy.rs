use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tracing::info;

use crate::error::{Result, SecretsError};

/// A single PCR policy entry: expected SHA-256 value for a PCR index.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PcrPolicy {
    pub pcr_index: u32,
    pub expected_value: [u8; 32],
    pub description: String,
}

/// Attestation policy for a specific workload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkloadPolicy {
    pub tenant: String,
    pub workload: String,
    pub required_pcrs: Vec<PcrPolicy>,
    pub allowed_secrets: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Persistent policy store backed by JSON files.
pub struct PolicyStore {
    store_dir: PathBuf,
    pub policies: Arc<RwLock<HashMap<String, WorkloadPolicy>>>,
}

impl PolicyStore {
    /// Load all policies from `store_dir/<tenant>/<workload>.policy.json`.
    pub fn new(store_dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&store_dir)?;
        let mut policies = HashMap::new();

        // Scan for tenant directories.
        if let Ok(entries) = std::fs::read_dir(&store_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let _tenant = entry
                    .file_name()
                    .to_string_lossy()
                    .to_string();

                if let Ok(files) = std::fs::read_dir(&path) {
                    for file in files.flatten() {
                        let fname = file.file_name().to_string_lossy().to_string();
                        if fname.ends_with(".policy.json") {
                            if let Ok(content) = std::fs::read_to_string(file.path()) {
                                if let Ok(policy) =
                                    serde_json::from_str::<WorkloadPolicy>(&content)
                                {
                                    let key =
                                        format!("{}/{}", policy.tenant, policy.workload);
                                    policies.insert(key, policy);
                                }
                            }
                        }
                    }
                }
            }
        }

        let count = policies.len();
        info!(count, "loaded attestation policies");

        Ok(Self {
            store_dir,
            policies: Arc::new(RwLock::new(policies)),
        })
    }

    /// Set or update a workload policy.
    pub async fn set_policy(&self, policy: WorkloadPolicy) -> Result<()> {
        let key = format!("{}/{}", policy.tenant, policy.workload);
        let dir = self.store_dir.join(&policy.tenant);
        std::fs::create_dir_all(&dir)?;

        let path = dir.join(format!("{}.policy.json", policy.workload));
        let json = serde_json::to_string_pretty(&policy).map_err(|e| {
            SecretsError::PolicyNotFound {
                tenant: format!("serialize: {e}"),
            }
        })?;

        // Atomic write via temp file + rename.
        let tmp_path = dir.join(format!(".{}.policy.json.tmp", policy.workload));
        std::fs::write(&tmp_path, &json)?;
        std::fs::rename(&tmp_path, &path)?;

        let mut policies = self.policies.write().await;
        policies.insert(key, policy);

        Ok(())
    }

    /// Get a specific workload policy.
    pub async fn get_policy(&self, tenant: &str, workload: &str) -> Result<WorkloadPolicy> {
        let key = format!("{tenant}/{workload}");
        let policies = self.policies.read().await;
        policies.get(&key).cloned().ok_or_else(|| {
            SecretsError::PolicyNotFound {
                tenant: tenant.to_string(),
            }
        })
    }

    /// List all policies for a tenant.
    pub async fn list_policies(&self, tenant: &str) -> Vec<WorkloadPolicy> {
        let policies = self.policies.read().await;
        policies
            .values()
            .filter(|p| p.tenant == tenant)
            .cloned()
            .collect()
    }

    /// Delete a workload policy.
    pub async fn delete_policy(&self, tenant: &str, workload: &str) -> Result<()> {
        let key = format!("{tenant}/{workload}");
        let path = self
            .store_dir
            .join(tenant)
            .join(format!("{workload}.policy.json"));

        if path.exists() {
            std::fs::remove_file(&path)?;
        }

        let mut policies = self.policies.write().await;
        policies.remove(&key);

        Ok(())
    }

    /// Verify presented PCR values against the policy for a workload.
    pub async fn verify_pcrs(
        &self,
        tenant: &str,
        workload: &str,
        presented_pcrs: &HashMap<u32, [u8; 32]>,
    ) -> Result<()> {
        let policy = self.get_policy(tenant, workload).await?;

        for pcr_policy in &policy.required_pcrs {
            let presented = presented_pcrs.get(&pcr_policy.pcr_index).ok_or_else(|| {
                SecretsError::AttestationFailed {
                    workload: workload.to_string(),
                    reason: format!("missing PCR[{}]", pcr_policy.pcr_index),
                }
            })?;

            if presented != &pcr_policy.expected_value {
                return Err(SecretsError::QuoteVerificationFailed {
                    workload: workload.to_string(),
                    pcr: pcr_policy.pcr_index,
                    expected: hex::encode(pcr_policy.expected_value),
                    got: hex::encode(presented),
                });
            }
        }

        Ok(())
    }
}
