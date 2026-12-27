#![deny(unsafe_code)]

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::config::StorageConfig;
use crate::error::{Result, StorageError};
use crate::tpm;

// ── Credential types ─────────────────────────────────────────────────────────

/// NAS credentials — password is zeroized on drop.
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct NasCredentials {
    pub username: String,
    pub password: String,
}

// ── SecretStore ──────────────────────────────────────────────────────────────

/// Each replacement is one atomic record containing only TPM object blobs
/// and authenticated ciphertext. No persistent handle allocation for new records.
#[derive(Serialize, Deserialize)]
struct SealedRecord {
    public: Vec<u8>,
    private: Vec<u8>,
}

trait Backend: Send + Sync {
    fn available(&self) -> bool;
    fn seal(&self, data: &[u8]) -> Result<SealedRecord>;
    fn unseal(&self, record: &SealedRecord) -> Result<Vec<u8>>;
}

struct Hardware;

impl Backend for Hardware {
    fn available(&self) -> bool {
        tpm::is_tpm_available()
    }

    fn seal(&self, data: &[u8]) -> Result<SealedRecord> {
        let dir = tempfile::tempdir()?;
        let public = dir.path().join("key.pub");
        let private = dir.path().join("key.priv");
        katana_crypto::tpm::seal_to_object_files(data, &public, &private)
            .map_err(|e| StorageError::TpmFailed(e.to_string()))?;
        Ok(SealedRecord {
            public: std::fs::read(public)?,
            private: std::fs::read(private)?,
        })
    }

    fn unseal(&self, record: &SealedRecord) -> Result<Vec<u8>> {
        let dir = tempfile::tempdir()?;
        let public = dir.path().join("key.pub");
        let private = dir.path().join("key.priv");
        std::fs::write(&public, &record.public)?;
        std::fs::write(&private, &record.private)?;
        katana_crypto::tpm::unseal_from_object_files(&public, &private, &[0, 1, 7, 11, 14])
            .map_err(|e| StorageError::TpmFailed(e.to_string()))
    }
}

pub struct SecretStore {
    data_dir: PathBuf,
    backend: Box<dyn Backend>,
    mutation: tokio::sync::Mutex<()>,
}

fn remove_if_present(path: &std::path::Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

impl SecretStore {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            backend: Box::new(Hardware),
            mutation: Default::default(),
        }
    }

    fn require_hardware(&self, cfg: &StorageConfig) -> Result<()> {
        if !cfg.tpm_enabled || !self.backend.available() {
            return Err(StorageError::TpmFailed(
                "NAS credentials require TPM2 sealing".into(),
            ));
        }
        Ok(())
    }

    fn persist(&self, dir: &std::path::Path, name: &str, data: &[u8]) -> Result<()> {
        use std::io::Write;
        let record = self.backend.seal(data)?;
        let check = zeroize::Zeroizing::new(self.backend.unseal(&record)?);
        if check.as_slice() != data {
            return Err(StorageError::TpmFailed(
                "NAS sealing verification failed".into(),
            ));
        }
        std::fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, &record)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(dir.join(format!("{name}.tpm")))
            .map_err(|e| e.error)?;
        std::fs::File::open(dir)?.sync_all()?;
        Self::remove_legacy(dir, name)
    }

    fn remove_legacy(dir: &std::path::Path, name: &str) -> Result<()> {
        remove_if_present(&dir.join(format!("{name}.sealed")))?;
        let handle = dir.join(format!("{name}.handle"));
        if handle.try_exists()? {
            tpm::evict_handle(Self::read_handle(&handle)?)?;
            remove_if_present(&handle)?;
        }
        Ok(())
    }

    fn read_handle(path: &std::path::Path) -> Result<u32> {
        std::fs::read_to_string(path)?
            .trim()
            .parse()
            .map_err(|_| StorageError::TpmFailed("invalid NAS key handle".into()))
    }

    pub async fn store_credentials(
        &self,
        secret_name: &str,
        tenant: &str,
        creds: &NasCredentials,
        cfg: &StorageConfig,
    ) -> Result<()> {
        let _guard = self.mutation.lock().await;
        self.require_hardware(cfg)?;
        let dir = self.checked_dir(tenant, secret_name)?;
        let bytes = zeroize::Zeroizing::new(serde_json::to_vec(creds)?);
        self.persist(&dir, secret_name, &bytes)
    }

    pub async fn load_credentials(
        &self,
        secret_name: &str,
        tenant: &str,
        cfg: &StorageConfig,
    ) -> Result<NasCredentials> {
        let _guard = self.mutation.lock().await;
        self.require_hardware(cfg)?;
        let dir = self.checked_dir(tenant, secret_name)?;
        let record = dir.join(format!("{secret_name}.tpm"));
        let handle = dir.join(format!("{secret_name}.handle"));
        if record.try_exists()? {
            let sealed = serde_json::from_slice(&std::fs::read(record)?)?;
            let raw = zeroize::Zeroizing::new(self.backend.unseal(&sealed)?);
            let credentials = serde_json::from_slice(&raw)?;
            Self::remove_legacy(&dir, secret_name)?;
            return Ok(credentials);
        }
        // Never downgrade a TPM record to a stale plaintext copy. A legacy disk
        // record may only be returned after verified migration to the TPM.
        let raw = zeroize::Zeroizing::new(if handle.try_exists()? {
            tpm::unseal_key(Self::read_handle(&handle)?)?
        } else {
            std::fs::read(dir.join(format!("{secret_name}.sealed"))).map_err(|_| {
                StorageError::SecretNotFound {
                    secret_id: secret_name.into(),
                }
            })?
        });
        let credentials: NasCredentials = serde_json::from_slice(&raw)?;
        let canonical = zeroize::Zeroizing::new(serde_json::to_vec(&credentials)?);
        self.persist(&dir, secret_name, &canonical)?;
        Ok(credentials)
    }

    pub fn secret_exists(&self, secret_name: &str, tenant: &str) -> bool {
        self.checked_dir(tenant, secret_name).is_ok_and(|dir| {
            ["tpm", "handle", "sealed"]
                .iter()
                .any(|ext| dir.join(format!("{secret_name}.{ext}")).is_file())
        })
    }

    pub async fn delete_secret(
        &self,
        secret_name: &str,
        tenant: &str,
        _cfg: &StorageConfig,
    ) -> Result<()> {
        let _guard = self.mutation.lock().await;
        let dir = self.checked_dir(tenant, secret_name)?;
        Self::remove_legacy(&dir, secret_name)?;
        remove_if_present(&dir.join(format!("{secret_name}.tpm")))
    }

    fn checked_dir(&self, tenant: &str, name: &str) -> Result<PathBuf> {
        if [tenant, name]
            .iter()
            .any(|s| s.is_empty() || matches!(*s, "." | "..") || s.contains(['/', '\\', '\0']))
        {
            return Err(StorageError::InvalidVolumeRequest(
                "invalid tenant or NAS secret name".into(),
            ));
        }
        Ok(self.secrets_dir(tenant))
    }

    /// List secret names for a tenant.
    pub fn list_secrets(&self, tenant: &str) -> Vec<String> {
        let Ok(secrets_dir) = self.checked_dir(tenant, "list") else {
            return Vec::new();
        };
        let mut names = Vec::new();

        if let Ok(entries) = std::fs::read_dir(&secrets_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let ext = path.extension().and_then(|e| e.to_str());
                    if matches!(ext, Some("tpm" | "handle" | "sealed")) {
                        let name = stem.to_string();
                        if !names.contains(&name) {
                            names.push(name);
                        }
                    }
                }
            }
        }

        names
    }

    /// Build the secrets directory path for a tenant.
    fn secrets_dir(&self, tenant: &str) -> PathBuf {
        self.data_dir.join("tenants").join(tenant).join("secrets")
    }
}

#[cfg(test)]
mod tests;
