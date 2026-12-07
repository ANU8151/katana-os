#![deny(unsafe_code)]

use tracing::info;

use crate::error::{Result, StorageError};

/// Seal a key into the TPM2 at a persistent handle.
pub fn seal_key(key: &[u8], handle: u32) -> Result<()> {
    katana_crypto::tpm::seal_to_handle(key, handle)
        .map_err(|error| StorageError::TpmFailed(error.to_string()))?;
    info!(
        handle = format_args!("0x{handle:08x}"),
        "key sealed to TPM2"
    );
    Ok(())
}

/// Unseal a key from the TPM2.
pub fn unseal_key(handle: u32) -> Result<Vec<u8>> {
    let key = katana_crypto::tpm::unseal_from_handle(handle)
        .map_err(|error| StorageError::TpmFailed(error.to_string()))?;
    info!(
        handle = format_args!("0x{handle:08x}"),
        "key unsealed from TPM2"
    );
    Ok(key)
}

/// Remove a persistent handle from the TPM2.
pub fn evict_handle(handle: u32) -> Result<()> {
    katana_crypto::tpm::evict_handle(handle)
        .map_err(|error| StorageError::TpmFailed(error.to_string()))?;
    info!(
        handle = format_args!("0x{handle:08x}"),
        "TPM2 handle evicted"
    );
    Ok(())
}

/// Check if a TPM2 device is available.
pub fn is_tpm_available() -> bool {
    katana_crypto::tpm::is_tpm_available()
}
