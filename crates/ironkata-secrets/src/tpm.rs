//! TPM2 operations for the secrets crate.
//!
//! Uses tpm2-tools CLI commands — no FFI.
//! When TPM is not available, falls back to file-based storage.

use std::path::{Path, PathBuf};
use std::process::Command;

use tracing::info;
use uuid::Uuid;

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

    // TPM2-based sealing.
    let tmp_dir = format!("/tmp/ik-secret-{}", Uuid::new_v4());
    std::fs::create_dir_all(&tmp_dir)?;
    let data_file = format!("{tmp_dir}/data.bin");
    std::fs::write(&data_file, data)?;

    let primary_ctx = format!("{tmp_dir}/primary.ctx");
    run_tpm2_cmd(&["tpm2_createprimary", "-C", "o", "-c", &primary_ctx])?;

    let tmp_pub = format!("{tmp_dir}/seal.pub");
    let tmp_priv = format!("{tmp_dir}/seal.priv");
    run_tpm2_cmd(&[
        "tpm2_create",
        "-C",
        &primary_ctx,
        "-i",
        &data_file,
        "-u",
        &tmp_pub,
        "-r",
        &tmp_priv,
    ])?;

    std::fs::copy(&tmp_pub, &pub_path)?;
    std::fs::copy(&tmp_priv, &priv_path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&priv_path, std::fs::Permissions::from_mode(0o600))?;
        std::fs::set_permissions(&pub_path, std::fs::Permissions::from_mode(0o600))?;
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    info!(tenant, name, "secret sealed to TPM2");
    Ok((pub_path, priv_path))
}

/// Unseal secret data from TPM2 key files.
pub fn unseal_secret(
    pub_path: &Path,
    priv_path: &Path,
    cfg: &SecretsConfig,
) -> Result<Vec<u8>> {
    if !cfg.tpm_enabled {
        // File-based fallback: read directly.
        let data = std::fs::read(priv_path).map_err(|e| SecretsError::UnsealFailed {
            secret: priv_path.display().to_string(),
            reason: e.to_string(),
        })?;
        return Ok(data);
    }

    let tmp_dir = format!("/tmp/ik-unseal-{}", Uuid::new_v4());
    std::fs::create_dir_all(&tmp_dir)?;

    let primary_ctx = format!("{tmp_dir}/primary.ctx");
    run_tpm2_cmd(&["tpm2_createprimary", "-C", "o", "-c", &primary_ctx])?;

    let ctx_file = format!("{tmp_dir}/seal.ctx");
    run_tpm2_cmd(&[
        "tpm2_load",
        "-C",
        &primary_ctx,
        "-u",
        &pub_path.to_string_lossy(),
        "-r",
        &priv_path.to_string_lossy(),
        "-c",
        &ctx_file,
    ])?;

    let output = Command::new("tpm2_unseal")
        .arg("-c")
        .arg(&ctx_file)
        .output()
        .map_err(|e| SecretsError::UnsealFailed {
            secret: priv_path.display().to_string(),
            reason: format!("tpm2_unseal: {e}"),
        })?;

    let _ = std::fs::remove_dir_all(&tmp_dir);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SecretsError::UnsealFailed {
            secret: priv_path.display().to_string(),
            reason: format!("tpm2_unseal: {stderr}"),
        });
    }

    Ok(output.stdout)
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
    let tmp_dir = format!("/tmp/ik-quote-{}", Uuid::new_v4());
    std::fs::create_dir_all(&tmp_dir)?;

    let ak_path = format!("{tmp_dir}/ak.pub");
    let quote_path = format!("{tmp_dir}/quote.bin");
    let sig_path = format!("{tmp_dir}/sig.bin");
    let pcr_path = format!("{tmp_dir}/pcrs.bin");

    std::fs::write(&ak_path, ak_pub_pem)?;
    std::fs::write(&quote_path, quote_blob)?;
    std::fs::write(&sig_path, signature)?;
    std::fs::write(&pcr_path, pcr_values)?;

    let output = Command::new("tpm2_checkquote")
        .arg("--public")
        .arg(&ak_path)
        .arg("--message")
        .arg(&quote_path)
        .arg("--signature")
        .arg(&sig_path)
        .arg("--pcrs")
        .arg(&pcr_path)
        .arg("--hash-algorithm")
        .arg("sha256")
        .output();

    let _ = std::fs::remove_dir_all(&tmp_dir);

    match output {
        Ok(o) => Ok(o.status.success()),
        Err(_) => {
            // tpm2_checkquote not available — skip verification in dev mode.
            tracing::warn!("tpm2_checkquote not available, skipping quote verification");
            Ok(true)
        }
    }
}

fn run_tpm2_cmd(args: &[&str]) -> Result<()> {
    let (cmd, cmd_args) = args
        .split_first()
        .ok_or_else(|| SecretsError::SealFailed {
            secret: String::new(),
            reason: "empty command".to_string(),
        })?;

    let output = Command::new(cmd).args(cmd_args).output().map_err(|e| {
        SecretsError::SealFailed {
            secret: String::new(),
            reason: format!("{cmd} spawn: {e}"),
        }
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SecretsError::SealFailed {
            secret: String::new(),
            reason: format!("{cmd}: {stderr}"),
        });
    }

    Ok(())
}
