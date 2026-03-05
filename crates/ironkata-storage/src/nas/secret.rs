#![deny(unsafe_code)]

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tracing::info;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::config::StorageConfig;
use crate::error::{Result, StorageError};
use crate::tpm;

// ── Credential types ─────────────────────────────────────────────────────────

/// NAS credentials — password is zeroized on drop.
#[derive(Debug, Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct NasCredentials {
    pub username: String,
    pub password: String,
}

// ── SecretStore ──────────────────────────────────────────────────────────────

/// Manages encrypted NAS credentials.
///
/// Credentials are serialized as JSON, sealed via the TPM2 (reusing
/// `tpm::seal_key`), and written as `.priv` / `.pub` files under
/// `/var/lib/ironkata/tenants/<tenant>/secrets/`.
///
/// When TPM is unavailable, the raw sealed blob is stored on disk (same as
/// the volume key fallback).
pub struct SecretStore {
    data_dir: PathBuf,
}

impl SecretStore {
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    /// Store encrypted credentials for a NAS secret.
    pub async fn store_credentials(
        &self,
        secret_name: &str,
        tenant: &str,
        creds: &NasCredentials,
        cfg: &StorageConfig,
    ) -> Result<()> {
        let secrets_dir = self.secrets_dir(tenant);
        std::fs::create_dir_all(&secrets_dir)?;

        // Serialize credentials as JSON.
        let mut json_bytes = serde_json::to_vec(creds)?;

        if cfg.tpm_enabled && tpm::is_tpm_available() {
            // Seal via TPM: write .priv and .pub blobs using tpm2-tools.
            let handle = self.next_tpm_handle(tenant, cfg);
            tpm::seal_key(&json_bytes, handle)?;

            // Store handle reference so we can unseal later.
            let handle_file = secrets_dir.join(format!("{secret_name}.handle"));
            std::fs::write(&handle_file, handle.to_string())?;

            info!(secret_name, tenant, handle, "NAS secret sealed to TPM2");
        } else {
            // Fallback: write raw blob to disk.
            let blob_path = secrets_dir.join(format!("{secret_name}.sealed"));
            std::fs::write(&blob_path, &json_bytes)?;

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(
                    &blob_path,
                    std::fs::Permissions::from_mode(0o600),
                );
            }

            info!(secret_name, tenant, "NAS secret stored to disk (no TPM)");
        }

        // Zeroize plaintext JSON bytes.
        json_bytes.zeroize();

        Ok(())
    }

    /// Load and decrypt credentials for a NAS secret.
    pub async fn load_credentials(
        &self,
        secret_name: &str,
        tenant: &str,
        cfg: &StorageConfig,
    ) -> Result<NasCredentials> {
        let secrets_dir = self.secrets_dir(tenant);

        let mut raw_bytes: Vec<u8>;

        // Try TPM unseal first.
        let handle_file = secrets_dir.join(format!("{secret_name}.handle"));
        if handle_file.exists() && cfg.tpm_enabled {
            let handle_str = std::fs::read_to_string(&handle_file)?;
            let handle: u32 = handle_str.trim().parse().map_err(|e| {
                StorageError::SecretNotFound {
                    secret_id: format!("{secret_name}: parse handle: {e}"),
                }
            })?;

            raw_bytes = tpm::unseal_key(handle)?;
        } else {
            // Fallback: read disk blob.
            let blob_path = secrets_dir.join(format!("{secret_name}.sealed"));
            raw_bytes = std::fs::read(&blob_path).map_err(|e| {
                StorageError::SecretNotFound {
                    secret_id: format!("{secret_name}: {e}"),
                }
            })?;
        }

        let creds: NasCredentials = serde_json::from_slice(&raw_bytes).map_err(|e| {
            StorageError::SecretNotFound {
                secret_id: format!("{secret_name}: deserialize: {e}"),
            }
        })?;

        // Zeroize intermediate bytes.
        raw_bytes.zeroize();

        Ok(creds)
    }

    /// Check whether a secret exists on disk.
    pub fn secret_exists(&self, secret_name: &str, tenant: &str) -> bool {
        let secrets_dir = self.secrets_dir(tenant);
        secrets_dir.join(format!("{secret_name}.handle")).exists()
            || secrets_dir.join(format!("{secret_name}.sealed")).exists()
    }

    /// Delete a secret and its TPM handle.
    pub async fn delete_secret(
        &self,
        secret_name: &str,
        tenant: &str,
        cfg: &StorageConfig,
    ) -> Result<()> {
        let secrets_dir = self.secrets_dir(tenant);

        // Evict TPM handle if present.
        let handle_file = secrets_dir.join(format!("{secret_name}.handle"));
        if handle_file.exists() && cfg.tpm_enabled {
            if let Ok(handle_str) = std::fs::read_to_string(&handle_file) {
                if let Ok(handle) = handle_str.trim().parse::<u32>() {
                    let _ = tpm::evict_handle(handle);
                }
            }
            let _ = std::fs::remove_file(&handle_file);
        }

        // Remove disk blob.
        let blob_path = secrets_dir.join(format!("{secret_name}.sealed"));
        if blob_path.exists() {
            let _ = std::fs::remove_file(&blob_path);
        }

        info!(secret_name, tenant, "NAS secret deleted");
        Ok(())
    }

    /// List secret names for a tenant.
    pub fn list_secrets(&self, tenant: &str) -> Vec<String> {
        let secrets_dir = self.secrets_dir(tenant);
        let mut names = Vec::new();

        if let Ok(entries) = std::fs::read_dir(&secrets_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let ext = path.extension().and_then(|e| e.to_str());
                    if ext == Some("handle") || ext == Some("sealed") {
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
        self.data_dir
            .join("tenants")
            .join(tenant)
            .join("secrets")
    }

    /// Compute next TPM handle for secrets (in a different range from volume handles).
    fn next_tpm_handle(&self, tenant: &str, cfg: &StorageConfig) -> u32 {
        let base = cfg.tpm_handle_base + 0x1000; // Offset from volume handles.
        let secrets_dir = self.secrets_dir(tenant);

        let max_handle = std::fs::read_dir(&secrets_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                e.path()
                    .extension()
                    .and_then(|e| e.to_str())
                    == Some("handle")
            })
            .filter_map(|e| {
                std::fs::read_to_string(e.path())
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
            })
            .max()
            .unwrap_or(base.saturating_sub(1));

        max_handle + 1
    }
}
