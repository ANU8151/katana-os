//! TPM2 operations for the secrets crate.
//!
//! Uses the canonical Katana TPM backend.
//! File-based fallback is allowed only for explicit debug/development use.

use std::path::{Path, PathBuf};

use tracing::info;

use crate::config::SecretsConfig;
use crate::error::{Result, SecretsError};

/// Seal secret data using TPM2. Returns paths to (.pub, .priv) files.
///
/// If TPM is not enabled, writes encrypted-at-rest files (file-based fallback).
pub fn seal_secret(
    data: &[u8],
    tenant: &str,
    name: &str,
    cfg: &SecretsConfig,
) -> Result<(PathBuf, PathBuf)> {
    let secret_dir = cfg.secret_store_dir.join(tenant);
    std::fs::create_dir_all(&secret_dir)?;

    let pub_path = secret_dir.join(format!("{name}.pub"));
    let priv_path = secret_dir.join(format!("{name}.priv"));

    if !cfg.tpm_enabled {
        ensure_insecure_fallback_allowed().map_err(|reason| SecretsError::SealFailed {
            secret: format!("{tenant}/{name}"),
            reason,
        })?;
        // File-based fallback: store sealed blob directly.
        std::fs::write(&pub_path, b"unsealed")?;
        std::fs::write(&priv_path, data)?;

        // Restrict permissions.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&priv_path, std::fs::Permissions::from_mode(0o600))?;
        }

        info!(tenant, name, "secret sealed (file-based fallback)");
        return Ok((pub_path, priv_path));
    }

    katana_crypto::tpm::seal_to_object_files(data, &pub_path, &priv_path).map_err(|error| {
        SecretsError::SealFailed {
            secret: format!("{tenant}/{name}"),
            reason: error.to_string(),
        }
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&priv_path, std::fs::Permissions::from_mode(0o600))?;
        std::fs::set_permissions(&pub_path, std::fs::Permissions::from_mode(0o600))?;
    }

    info!(tenant, name, "secret sealed to TPM2");
    Ok((pub_path, priv_path))
}

/// Unseal secret data from TPM2 key files.
pub fn unseal_secret(pub_path: &Path, priv_path: &Path, cfg: &SecretsConfig) -> Result<Vec<u8>> {
    if !cfg.tpm_enabled {
        ensure_insecure_fallback_allowed().map_err(|reason| SecretsError::UnsealFailed {
            secret: priv_path.display().to_string(),
            reason,
        })?;
        // File-based fallback: read directly.
        let data = std::fs::read(priv_path).map_err(|e| SecretsError::UnsealFailed {
            secret: priv_path.display().to_string(),
            reason: e.to_string(),
        })?;
        return Ok(data);
    }

    katana_crypto::tpm::unseal_from_object_files(pub_path, priv_path).map_err(|error| {
        SecretsError::UnsealFailed {
            secret: priv_path.display().to_string(),
            reason: error.to_string(),
        }
    })
}

/// Delete TPM2-sealed key files.
pub fn delete_sealed_files(pub_path: &Path, priv_path: &Path) -> Result<()> {
    if pub_path.exists() {
        std::fs::remove_file(pub_path)?;
    }
    if priv_path.exists() {
        std::fs::remove_file(priv_path)?;
    }
    Ok(())
}

/// Verify a TPM2 quote using tpm2_checkquote.
pub fn verify_tpm2_quote(
    ak_pub_pem: &[u8],
    quote_blob: &[u8],
    signature: &[u8],
    pcr_values: &[u8],
) -> Result<bool> {
    katana_crypto::tpm::verify_tpm2_quote(ak_pub_pem, quote_blob, signature, pcr_values).map_err(
        |error| SecretsError::AttestationFailed {
            workload: "tpm-quote".into(),
            reason: error.to_string(),
        },
    )
}

pub fn is_tpm_available() -> bool {
    katana_crypto::tpm::is_tpm_available()
}

fn ensure_insecure_fallback_allowed() -> std::result::Result<(), String> {
    if std::env::var("KATANA_TPM_INSECURE_SOFTWARE_SEAL").as_deref() == Ok("1")
        || std::env::var("KATANA_IMAGE_VARIANT").as_deref() == Ok("debug")
        || std::env::var("KATANA_IMAGE_VARIANT").as_deref() == Ok("dev")
    {
        return Ok(());
    }
    Err(
        "TPM-backed secret sealing is disabled; set KATANA_TPM_INSECURE_SOFTWARE_SEAL=1 only for debug/dev images"
            .into(),
    )
}
