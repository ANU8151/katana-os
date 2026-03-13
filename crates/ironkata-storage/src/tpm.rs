#![deny(unsafe_code)]

use std::path::Path;
use std::process::Command;

use tracing::info;
use uuid::Uuid;

use crate::error::{Result, StorageError};

/// Seal a key into the TPM2 at a persistent handle.
///
/// Uses tpm2-tools CLI to avoid FFI. The key is passed via a temp file
/// that is immediately deleted after sealing.
pub fn seal_key(key: &[u8], handle: u32) -> Result<()> {
    // Write key to a temp file (will be deleted immediately after).
    let tmp_dir = format!("/tmp/ik-tpm-{}", Uuid::new_v4());
    std::fs::create_dir_all(&tmp_dir)?;
    let key_file = format!("{tmp_dir}/key.bin");
    let ctx_file = format!("{tmp_dir}/seal.ctx");

    std::fs::write(&key_file, key)
        .map_err(|e| StorageError::TpmFailed(format!("write temp key: {e}")))?;

    // 1. Create primary context under owner hierarchy.
    let primary_ctx = format!("{tmp_dir}/primary.ctx");
    run_tpm2_cmd(&["tpm2_createprimary", "-C", "o", "-c", &primary_ctx])?;

    // 2. Seal the key data.
    let pub_file = format!("{tmp_dir}/seal.pub");
    let priv_file = format!("{tmp_dir}/seal.priv");
    run_tpm2_cmd(&[
        "tpm2_create",
        "-C",
        &primary_ctx,
        "-i",
        &key_file,
        "-u",
        &pub_file,
        "-r",
        &priv_file,
    ])?;

    // 3. Load the sealed object.
    run_tpm2_cmd(&[
        "tpm2_load",
        "-C",
        &primary_ctx,
        "-u",
        &pub_file,
        "-r",
        &priv_file,
        "-c",
        &ctx_file,
    ])?;

    // 4. Persist the sealed object.
    let handle_hex = format!("0x{handle:08x}");
    run_tpm2_cmd(&["tpm2_evictcontrol", "-C", "o", "-c", &ctx_file, &handle_hex])?;

    // Cleanup temp files.
    let _ = std::fs::remove_dir_all(&tmp_dir);

    info!(handle = handle_hex, "key sealed to TPM2");
    Ok(())
}

/// Unseal a key from the TPM2.
pub fn unseal_key(handle: u32) -> Result<Vec<u8>> {
    let handle_hex = format!("0x{handle:08x}");

    let output = Command::new("tpm2_unseal")
        .arg("-c")
        .arg(&handle_hex)
        .output()
        .map_err(|e| StorageError::TpmFailed(format!("tpm2_unseal spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::TpmFailed(format!(
            "tpm2_unseal {handle_hex}: {stderr}"
        )));
    }

    info!(handle = handle_hex, "key unsealed from TPM2");
    Ok(output.stdout)
}

/// Remove a persistent handle from the TPM2.
pub fn evict_handle(handle: u32) -> Result<()> {
    let handle_hex = format!("0x{handle:08x}");

    let output = Command::new("tpm2_evictcontrol")
        .arg("-C")
        .arg("o")
        .arg("-c")
        .arg(&handle_hex)
        .output()
        .map_err(|e| StorageError::TpmFailed(format!("tpm2_evictcontrol spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::TpmFailed(format!(
            "tpm2_evictcontrol {handle_hex}: {stderr}"
        )));
    }

    info!(handle = handle_hex, "TPM2 handle evicted");
    Ok(())
}

/// Run a tpm2-tools command and check exit status.
fn run_tpm2_cmd(args: &[&str]) -> Result<()> {
    let (cmd, cmd_args) = args
        .split_first()
        .ok_or_else(|| StorageError::TpmFailed("empty command".to_string()))?;

    let output = Command::new(cmd)
        .args(cmd_args)
        .output()
        .map_err(|e| StorageError::TpmFailed(format!("{cmd} spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::TpmFailed(format!("{cmd}: {stderr}")));
    }

    Ok(())
}

/// Check if a TPM2 device is available.
pub fn is_tpm_available() -> bool {
    Path::new("/dev/tpm0").exists() || Path::new("/dev/tpmrm0").exists()
}
