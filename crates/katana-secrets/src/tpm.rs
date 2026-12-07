//! Secret sealing through the shared Katana TPM backend.

use std::io::Write;
use std::path::{Path, PathBuf};

pub use katana_crypto::tpm::SecretSealingBackend;
use tracing::info;

use crate::config::SecretsConfig;
use crate::error::{Result, SecretsError};

const SOFTWARE_RECORD: &[u8] = b"unsealed";

/// Seal secret data using TPM2. Returns the public and private object paths.
pub fn seal_secret(
    data: &[u8],
    tenant: &str,
    name: &str,
    cfg: &SecretsConfig,
) -> Result<(PathBuf, PathBuf)> {
    for component in [tenant, name] {
        if component.is_empty()
            || matches!(component, "." | "..")
            || component.contains(['/', '\\', '\0'])
        {
            return Err(SecretsError::InvalidSecretName);
        }
    }

    let backend = SecretSealingBackend::detect();
    if backend == SecretSealingBackend::Disabled {
        return Err(SecretsError::SealingUnavailable);
    }

    let secret_dir = cfg.secret_store_dir.join(tenant);
    std::fs::create_dir_all(&secret_dir)?;

    let pub_path = secret_dir.join(format!("{name}.pub"));
    let priv_path = secret_dir.join(format!("{name}.priv"));

    if backend == SecretSealingBackend::Software {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&priv_path)?.write_all(data)?;
        std::fs::write(&pub_path, SOFTWARE_RECORD)?;
    } else {
        katana_crypto::tpm::seal_to_object_files(data, &pub_path, &priv_path).map_err(|error| {
            SecretsError::SealFailed {
                secret: format!("{tenant}/{name}"),
                reason: error.to_string(),
            }
        })?;
        info!(tenant, name, "secret sealed to TPM2");
    }

    Ok((pub_path, priv_path))
}

/// The public record identifies the format, so hardware discovery changes
/// never cause a hardware object to be interpreted as a software secret.
pub fn unseal_secret(pub_path: &Path, priv_path: &Path, cfg: &SecretsConfig) -> Result<Vec<u8>> {
    if std::fs::read(pub_path)? == SOFTWARE_RECORD {
        if !SecretSealingBackend::software_enabled() {
            return Err(SecretsError::SealingUnavailable);
        }
        return Ok(std::fs::read(priv_path)?);
    }

    if SecretSealingBackend::detect() != SecretSealingBackend::Hardware {
        return Err(SecretsError::SealingUnavailable);
    }

    katana_crypto::tpm::unseal_from_object_files(pub_path, priv_path, &cfg.pcr_policy).map_err(
        |error| SecretsError::UnsealFailed {
            secret: priv_path.display().to_string(),
            reason: error.to_string(),
        },
    )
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
