#![deny(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::config::StorageConfig;
use crate::error::{Result, StorageError};
use crate::tpm;

// ── Credential types ─────────────────────────────────────────────────────────

/// NAS credentials — password is zeroized on drop.
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
pub struct NasCredentials {
    pub username: String,
    pub password: String,
}

// ── SecretStore ──────────────────────────────────────────────────────────────

// The identity is sealed with the credentials, so renaming a valid object
// cannot authorize it for a different tenant or share. Old objects contained
// just the credentials and are upgraded on their first successful read.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Payload {
    Bound {
        tenant: String,
        name: String,
        credentials: NasCredentials,
    },
    Legacy(NasCredentials),
}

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
    fn read_legacy(&self, handle: u32) -> Result<Vec<u8>>;
    fn evict_legacy(&self, handle: u32) -> Result<()>;
}

struct Hardware;

impl Backend for Hardware {
    fn available(&self) -> bool {
        katana_crypto::tpm::SecretSealingBackend::detect()
            == katana_crypto::tpm::SecretSealingBackend::Hardware
    }

    fn seal(&self, data: &[u8]) -> Result<SealedRecord> {
        let dir = tempfile::tempdir()?;
        let public = dir.path().join("key.pub");
        let private = dir.path().join("key.priv");
        katana_crypto::tpm::seal_to_object_files(data, &public, &private)
            .map_err(|e| StorageError::TpmFailed(e.to_string()))?;
        Ok(SealedRecord {
            public: fs::read(public)?,
            private: fs::read(private)?,
        })
    }

    fn unseal(&self, record: &SealedRecord) -> Result<Vec<u8>> {
        let dir = tempfile::tempdir()?;
        let public = dir.path().join("key.pub");
        let private = dir.path().join("key.priv");
        fs::write(&public, &record.public)?;
        fs::write(&private, &record.private)?;
        katana_crypto::tpm::unseal_from_object_files(&public, &private, &[0, 1, 7, 11, 14])
            .map_err(|e| StorageError::TpmFailed(e.to_string()))
    }

    fn read_legacy(&self, handle: u32) -> Result<Vec<u8>> {
        tpm::unseal_key(handle)
    }

    fn evict_legacy(&self, handle: u32) -> Result<()> {
        tpm::evict_handle(handle)
    }
}

pub struct SecretStore {
    data_dir: PathBuf,
    backend: Box<dyn Backend>,
    mutation: tokio::sync::Mutex<()>,
}

// Only an absent record permits trying an older format. In particular, a
// dangling symlink is a damaged record, not evidence of a pre-TPM store.
fn regular_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(StorageError::StoreIo("invalid NAS credential file".into())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn decode_legacy(bytes: &[u8]) -> Result<NasCredentials> {
    serde_json::from_slice(bytes)
        .map_err(|_| StorageError::Serialization("invalid legacy NAS credentials".into()))
}

fn remove_if_present(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        result => result.map(|_| true).map_err(Into::into),
    }
}

struct LegacyKey {
    handle: u32,
    credentials: NasCredentials,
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

    fn persist(
        &self,
        dir: &Path,
        tenant: &str,
        name: &str,
        credentials: &NasCredentials,
    ) -> Result<()> {
        use std::io::Write;
        let data = Zeroizing::new(serde_json::to_vec(&Payload::Bound {
            tenant: tenant.into(),
            name: name.into(),
            credentials: credentials.clone(),
        })?);
        let record = self.backend.seal(&data)?;
        let check = Zeroizing::new(self.backend.unseal(&record)?);
        if check.as_slice() != data.as_slice() {
            return Err(StorageError::TpmFailed(
                "NAS sealing verification failed".into(),
            ));
        }
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, &record)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(dir.join(format!("{name}.tpm")))
            .map_err(|e| e.error)?;
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    // The legacy allocator started at tpm_handle_base + 0x1000 independently
    // for every tenant. Never act on a handle shared by multiple sidecars.
    fn legacy_key(&self, dir: &Path, name: &str, cfg: &StorageConfig) -> Result<Option<LegacyKey>> {
        let path = dir.join(format!("{name}.handle"));
        if !regular_file(&path)? {
            return Ok(None);
        }
        self.require_hardware(cfg)?;
        let handle = Self::read_handle(&path)?;
        // Only accept the first NAS-sized window above the volume namespace.
        const NAS_OFFSETS: std::ops::Range<u32> = 0x1000..0x2000;
        let in_range = handle
            .checked_sub(cfg.tpm_handle_base)
            .is_some_and(|offset| NAS_OFFSETS.contains(&offset));
        if !in_range || !(0x8100_0000..=0x81ff_ffff).contains(&handle) {
            return Err(StorageError::TpmFailed(
                "handle outside legacy NAS range".into(),
            ));
        }
        if katana_crypto::tpm::is_state_handle(handle)
            .map_err(|_| StorageError::TpmFailed("cannot check STATE handle reservation".into()))?
            || crate::volume::VolumeStore::load(cfg.state_file.clone())?
                .volumes
                .values()
                .any(|volume| volume.tpm_handle == Some(handle))
        {
            return Err(StorageError::TpmFailed("reserved NAS key handle".into()));
        }
        self.check_unique_handle(&path, handle)?;
        // A sidecar alone is not evidence that the object holds NAS credentials.
        let data = Zeroizing::new(self.backend.read_legacy(handle)?);
        Ok(Some(LegacyKey {
            handle,
            credentials: decode_legacy(&data)?,
        }))
    }

    fn check_unique_handle(&self, path: &Path, handle: u32) -> Result<()> {
        for tenant in fs::read_dir(self.data_dir.join("tenants"))? {
            let tenant = tenant?;
            if !tenant.file_type()?.is_dir() {
                continue;
            }
            let secrets = tenant.path().join("secrets");
            if secrets.is_symlink() {
                return Err(StorageError::StoreIo(
                    "invalid NAS credential directory".into(),
                ));
            }
            let entries = match fs::read_dir(secrets) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            for entry in entries {
                let other = entry?.path();
                if other != path
                    && other.extension().is_some_and(|ext| ext == "handle")
                    && regular_file(&other)?
                    && Self::read_handle(&other)? == handle
                {
                    return Err(StorageError::TpmFailed(
                        "ambiguous legacy NAS handle".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    fn read_handle(path: &Path) -> Result<u32> {
        fs::read_to_string(path)?
            .trim()
            .parse()
            .map_err(|_| StorageError::TpmFailed("invalid NAS key handle".into()))
    }

    fn remove_legacy(&self, dir: &Path, name: &str, legacy: Option<LegacyKey>) -> Result<()> {
        // Never retire the old key before the verified replacement and its
        // directory entry are durable. A failed eviction leaves its sidecar
        // available for the next cleanup attempt.
        let removed = remove_if_present(&dir.join(format!("{name}.sealed")))?;
        if !removed && legacy.is_none() {
            return Ok(());
        }
        if let Some(key) = legacy {
            self.backend.evict_legacy(key.handle)?;
            remove_if_present(&dir.join(format!("{name}.handle")))?;
        }
        fs::File::open(dir)?.sync_all()?;
        Ok(())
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
        let legacy = self.legacy_key(&dir, secret_name, cfg)?;
        self.persist(&dir, tenant, secret_name, creds)?;
        self.remove_legacy(&dir, secret_name, legacy)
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
        // Authenticate the current record before inspecting any legacy key.
        let current = if regular_file(&record)? {
            let sealed = serde_json::from_slice(&fs::read(record)?)
                .map_err(|_| StorageError::Serialization("invalid sealed NAS record".into()))?;
            let raw = Zeroizing::new(self.backend.unseal(&sealed)?);
            let payload = serde_json::from_slice(&raw).map_err(|_| {
                StorageError::Serialization("invalid sealed NAS credentials".into())
            })?;
            match payload {
                Payload::Bound {
                    tenant: owner,
                    name,
                    credentials,
                } => {
                    if owner != tenant || name != secret_name {
                        return Err(StorageError::TpmFailed(
                            "NAS credential identity mismatch".into(),
                        ));
                    }
                    Some((credentials, false))
                }
                Payload::Legacy(credentials) => Some((credentials, true)),
            }
        } else {
            None
        };
        let legacy = self.legacy_key(&dir, secret_name, cfg)?;
        let (credentials, migrate) = match (current, &legacy) {
            (Some(verified), _) => verified,
            (None, Some(key)) => (key.credentials.clone(), true),
            (None, None) => {
                let path = dir.join(format!("{secret_name}.sealed"));
                if !regular_file(&path)? {
                    return Err(StorageError::SecretNotFound {
                        secret_id: secret_name.into(),
                    });
                }
                (decode_legacy(&Zeroizing::new(fs::read(path)?))?, true)
            }
        };
        if migrate {
            self.persist(&dir, tenant, secret_name, &credentials)?;
        }
        self.remove_legacy(&dir, secret_name, legacy)?;
        Ok(credentials)
    }

    pub fn secret_exists(&self, secret_name: &str, tenant: &str) -> bool {
        self.checked_dir(tenant, secret_name).is_ok_and(|dir| {
            ["tpm", "handle", "sealed"]
                .iter()
                .any(|ext| regular_file(&dir.join(format!("{secret_name}.{ext}"))).unwrap_or(false))
        })
    }

    pub async fn delete_secret(
        &self,
        secret_name: &str,
        tenant: &str,
        cfg: &StorageConfig,
    ) -> Result<()> {
        let _guard = self.mutation.lock().await;
        let dir = self.checked_dir(tenant, secret_name)?;
        if !dir.try_exists()? {
            return Ok(());
        }
        let legacy = self.legacy_key(&dir, secret_name, cfg)?;
        self.remove_legacy(&dir, secret_name, legacy)?;
        remove_if_present(&dir.join(format!("{secret_name}.tpm")))?;
        fs::File::open(dir)?.sync_all()?;
        Ok(())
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
        let dir = self.secrets_dir(tenant);
        for component in dir.ancestors().take(3) {
            if component.is_symlink() {
                return Err(StorageError::InvalidVolumeRequest(
                    "invalid NAS credential directory".into(),
                ));
            }
        }
        Ok(dir)
    }

    /// List secret names for a tenant.
    pub fn list_secrets(&self, tenant: &str) -> Vec<String> {
        let Ok(secrets_dir) = self.checked_dir(tenant, "list") else {
            return Vec::new();
        };
        let mut names = Vec::new();

        if let Ok(entries) = fs::read_dir(&secrets_dir) {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|ty| ty.is_file()) {
                    continue;
                }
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
