use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tracing::{info, warn};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::config::SecretsConfig;
use crate::error::{Result, SecretsError};
use crate::policy::PolicyStore;
use crate::token::TokenCache;
use crate::tpm;

/// A secret value that is zeroized on drop.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SecretValue(pub String);

impl SecretValue {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

/// Summary of a secret (never includes the actual value).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretSummary {
    pub name: String,
    pub tenant: String,
    pub allowed_workloads: Vec<String>,
    pub last_rotated: DateTime<Utc>,
    pub rotation_interval_secs: u64,
}

/// Persistent record for a stored secret (metadata only, no plaintext).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretRecord {
    pub id: String,
    pub name: String,
    pub tenant: String,
    pub allowed_workloads: Vec<String>,
    pub rotation_interval_secs: u64,
    pub last_rotated: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub key_pub_path: PathBuf,
    pub key_priv_path: PathBuf,
}

impl SecretRecord {
    fn version(&self) -> String {
        format!("{}:{}", self.id, self.last_rotated)
    }
}

/// On-disk store for secret records (metadata, not values).
pub struct SecretStore {
    store_dir: PathBuf,
    records: Arc<RwLock<HashMap<String, SecretRecord>>>,
}

impl SecretStore {
    pub fn new(store_dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&store_dir)?;
        let mut records = HashMap::new();

        // Load existing records.
        if let Ok(entries) = std::fs::read_dir(&store_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let _tenant = entry.file_name().to_string_lossy().to_string();

                if let Ok(files) = std::fs::read_dir(&path) {
                    for file in files.flatten() {
                        let fname = file.file_name().to_string_lossy().to_string();
                        if fname.ends_with(".secret.json") {
                            if let Ok(content) = std::fs::read_to_string(file.path()) {
                                if let Ok(record) = serde_json::from_str::<SecretRecord>(&content) {
                                    let key = format!("{}/{}", record.tenant, record.name);
                                    records.insert(key, record);
                                }
                            }
                        }
                    }
                }
            }
        }

        let count = records.len();
        if count > 0 {
            info!(count, "loaded secret records");
        }

        Ok(Self {
            store_dir,
            records: Arc::new(RwLock::new(records)),
        })
    }

    pub async fn insert(&self, record: SecretRecord) -> Result<()> {
        let key = format!("{}/{}", record.tenant, record.name);
        let dir = self.store_dir.join(&record.tenant);
        std::fs::create_dir_all(&dir)?;

        let path = dir.join(format!("{}.secret.json", record.name));
        let json = serde_json::to_string_pretty(&record).map_err(|e| SecretsError::SealFailed {
            secret: record.name.clone(),
            reason: format!("serialize: {e}"),
        })?;
        std::fs::write(&path, &json)?;

        let mut records = self.records.write().await;
        records.insert(key, record);
        Ok(())
    }

    pub async fn get(&self, tenant: &str, name: &str) -> Option<SecretRecord> {
        let key = format!("{tenant}/{name}");
        let records = self.records.read().await;
        records.get(&key).cloned()
    }

    pub async fn remove(&self, tenant: &str, name: &str) -> Result<()> {
        let key = format!("{tenant}/{name}");
        let path = self
            .store_dir
            .join(tenant)
            .join(format!("{name}.secret.json"));

        if path.exists() {
            std::fs::remove_file(&path)?;
        }

        let mut records = self.records.write().await;
        records.remove(&key);
        Ok(())
    }

    pub async fn list_by_tenant(&self, tenant: &str) -> Vec<SecretRecord> {
        let records = self.records.read().await;
        records
            .values()
            .filter(|r| r.tenant == tenant)
            .cloned()
            .collect()
    }

    pub async fn update_rotated(&self, tenant: &str, name: &str) -> Result<()> {
        let key = format!("{tenant}/{name}");
        let mut records = self.records.write().await;

        if let Some(record) = records.get_mut(&key) {
            record.last_rotated = Utc::now();

            let dir = self.store_dir.join(tenant);
            let path = dir.join(format!("{name}.secret.json"));
            let json = serde_json::to_string_pretty(&record).map_err(|e| {
                SecretsError::RotationFailed {
                    secret: name.to_string(),
                    reason: format!("serialize: {e}"),
                }
            })?;
            std::fs::write(&path, &json)?;
        }

        Ok(())
    }
}

fn validate_binding(
    allowed_workloads: &[String],
    policy: Option<&crate::policy::WorkloadPolicy>,
    workload: &str,
    name: &str,
) -> Result<()> {
    if (!allowed_workloads.is_empty()
        && !allowed_workloads.iter().any(|allowed| allowed == workload))
        || policy
            .is_some_and(|policy| !policy.allowed_secrets.iter().any(|allowed| allowed == name))
    {
        return Err(SecretsError::AccessDenied {
            workload: workload.into(),
            secret: name.into(),
        });
    }
    Ok(())
}

/// Trusted node launch path. Never expose this as a value-returning RPC.
#[derive(Clone)]
pub struct WorkloadSecrets {
    pub manager: Arc<SecretManager>,
    pub policies: Arc<PolicyStore>,
}

impl WorkloadSecrets {
    async fn authorize(&self, tenant: &str, workload: &str, name: &str) -> Result<SecretRecord> {
        let record = self
            .manager
            .store
            .get(tenant, name)
            .await
            .filter(|record| record.tenant == tenant && record.name == name)
            .ok_or_else(|| SecretsError::SecretNotFound {
                tenant: tenant.into(),
                name: name.into(),
            })?;
        let policy = match self.policies.get_policy(tenant, workload).await {
            Ok(policy) => Some(policy),
            Err(SecretsError::PolicyNotFound { .. }) => None,
            Err(error) => return Err(error),
        };
        validate_binding(&record.allowed_workloads, policy.as_ref(), workload, name)?;
        Ok(record)
    }

    pub async fn version(&self, tenant: &str, workload: &str, name: &str) -> Result<String> {
        let record = self.authorize(tenant, workload, name).await?;
        Ok(record.version())
    }

    pub async fn unseal(
        &self,
        tenant: &str,
        workload: &str,
        name: &str,
    ) -> Result<(String, zeroize::Zeroizing<Vec<u8>>)> {
        let guard = self.manager.objects.clone().lock_owned().await;
        let record = self.authorize(tenant, workload, name).await?;
        let version = record.version();
        let config = self.manager.config.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            tpm::unseal_secret(&record.key_pub_path, &record.key_priv_path, &config)
                .map(|bytes| (version, zeroize::Zeroizing::new(bytes)))
                .map_err(|_| SecretsError::UnsealFailed {
                    secret: record.name,
                    reason: "sealed object unavailable or TPM policy unsatisfied".into(),
                })
        })
        .await
        .map_err(|_| std::io::Error::other("TPM worker unavailable"))?
    }
}

/// Secret manager: creates, retrieves, rotates, and deletes secrets.
pub struct SecretManager {
    store: SecretStore,
    pub token_cache: Arc<TokenCache>,
    config: SecretsConfig,
    // Keep both halves of the sealed object stable across unseal and rotation.
    objects: Arc<tokio::sync::Mutex<()>>,
}

impl SecretManager {
    pub async fn new(cfg: SecretsConfig, token_cache: Arc<TokenCache>) -> Result<Self> {
        let store = SecretStore::new(cfg.secret_store_dir.clone())?;
        Ok(Self {
            store,
            token_cache,
            config: cfg,
            objects: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// Create a new secret, sealed with TPM2.
    pub async fn create_secret(
        &self,
        tenant: &str,
        name: &str,
        value: &[u8],
        allowed_workloads: Vec<String>,
        rotation_interval_secs: u64,
    ) -> Result<()> {
        let _guard = self.objects.lock().await;
        // Check for duplicates.
        if self.store.get(tenant, name).await.is_some() {
            return Err(SecretsError::SealFailed {
                secret: name.to_string(),
                reason: "secret already exists".to_string(),
            });
        }

        // Seal the value.
        let (pub_path, priv_path) = tpm::seal_secret(value, tenant, name, &self.config)?;

        let now = Utc::now();
        let record = SecretRecord {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            tenant: tenant.to_string(),
            allowed_workloads,
            rotation_interval_secs,
            last_rotated: now,
            created_at: now,
            key_pub_path: pub_path,
            key_priv_path: priv_path,
        };

        self.store.insert(record).await?;
        // NOTE: value bytes are NOT logged — only the secret name.
        info!(tenant, name, "secret created");
        Ok(())
    }

    /// Retrieve a secret value using a valid attestation token.
    pub async fn get_secret(&self, token_id: &str, secret_name: &str) -> Result<SecretValue> {
        // 1. Verify token.
        let token = self.token_cache.verify_and_get(token_id).await?;

        let _guard = self.objects.lock().await;
        // 2. Load record.
        let record = self
            .store
            .get(&token.tenant, secret_name)
            .await
            .ok_or_else(|| SecretsError::SecretNotFound {
                tenant: token.tenant.clone(),
                name: secret_name.to_string(),
            })?;

        // 3. Check access control.
        if !record.allowed_workloads.contains(&token.workload) {
            return Err(SecretsError::AccessDenied {
                workload: token.workload.clone(),
                secret: secret_name.to_string(),
            });
        }

        // 4. Unseal value.
        let mut raw_bytes =
            tpm::unseal_secret(&record.key_pub_path, &record.key_priv_path, &self.config)?;

        // 5. Convert to SecretValue (ZeroizeOnDrop).
        let value = SecretValue(String::from_utf8_lossy(&raw_bytes).to_string());

        // 6. Zeroize raw bytes immediately.
        raw_bytes.zeroize();

        Ok(value)
    }

    /// Delete a secret and its sealed key files.
    pub async fn delete_secret(&self, tenant: &str, name: &str) -> Result<()> {
        let _guard = self.objects.lock().await;
        let record =
            self.store
                .get(tenant, name)
                .await
                .ok_or_else(|| SecretsError::SecretNotFound {
                    tenant: tenant.to_string(),
                    name: name.to_string(),
                })?;

        // Delete TPM2 key files.
        tpm::delete_sealed_files(&record.key_pub_path, &record.key_priv_path)?;

        // Remove from store.
        self.store.remove(tenant, name).await?;

        info!(tenant, name, "secret deleted");
        Ok(())
    }

    /// Rotate a secret: seal new value, replace old key files.
    pub async fn rotate_secret(&self, tenant: &str, name: &str, new_value: &[u8]) -> Result<()> {
        let _guard = self.objects.lock().await;
        let record =
            self.store
                .get(tenant, name)
                .await
                .ok_or_else(|| SecretsError::SecretNotFound {
                    tenant: tenant.to_string(),
                    name: name.to_string(),
                })?;

        // Seal new value with temp name.
        let temp_name = format!(".rotate-{}", uuid::Uuid::new_v4());
        let (new_pub, new_priv) = tpm::seal_secret(new_value, tenant, &temp_name, &self.config)?;

        // Atomically replace old key files.
        std::fs::rename(&new_pub, &record.key_pub_path).map_err(|e| {
            SecretsError::RotationFailed {
                secret: name.to_string(),
                reason: format!("rename pub: {e}"),
            }
        })?;
        std::fs::rename(&new_priv, &record.key_priv_path).map_err(|e| {
            SecretsError::RotationFailed {
                secret: name.to_string(),
                reason: format!("rename priv: {e}"),
            }
        })?;

        // Update rotation timestamp.
        self.store.update_rotated(tenant, name).await?;

        info!(tenant, name, "secret rotated");
        Ok(())
    }

    /// List secret summaries for a tenant (never includes plaintext values).
    pub async fn list_secrets(&self, tenant: &str) -> Vec<SecretSummary> {
        let records = self.store.list_by_tenant(tenant).await;
        records
            .into_iter()
            .map(|r| SecretSummary {
                name: r.name,
                tenant: r.tenant,
                allowed_workloads: r.allowed_workloads,
                last_rotated: r.last_rotated,
                rotation_interval_secs: r.rotation_interval_secs,
            })
            .collect()
    }

    /// Spawn background rotation checker.
    pub fn spawn_rotation_checker(manager: Arc<SecretManager>) {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(StdDuration::from_secs(3600));
            loop {
                interval.tick().await;
                // Check all tenants for secrets needing rotation.
                let records = manager.store.records.read().await;
                for record in records.values() {
                    if record.rotation_interval_secs == 0 {
                        continue;
                    }
                    let rotation_due = record.last_rotated
                        + Duration::seconds(record.rotation_interval_secs as i64);
                    if Utc::now() > rotation_due {
                        warn!(
                            tenant = %record.tenant,
                            name = %record.name,
                            last_rotated = %record.last_rotated,
                            "secret rotation overdue — operator must provide new value via CLI"
                        );
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workload_secret_requires_both_access_lists_when_present() {
        let now = Utc::now();
        let mut policy = crate::policy::WorkloadPolicy {
            tenant: "demo".into(),
            workload: "database".into(),
            required_pcrs: Vec::new(),
            allowed_secrets: vec![],
            created_at: now,
            updated_at: now,
        };
        assert!(validate_binding(&[], None, "database", "pass").is_ok());
        assert!(validate_binding(&[], Some(&policy), "database", "pass").is_err());
        policy.allowed_secrets.push("pass".into());
        assert!(validate_binding(&[], Some(&policy), "database", "pass").is_ok());
        assert!(validate_binding(&["other".into()], Some(&policy), "database", "pass").is_err());
        assert!(
            validate_binding(&["database".into()], Some(&policy), "database", "another").is_err()
        );
    }
}
