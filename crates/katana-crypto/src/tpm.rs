use tracing::{info, warn};
use zeroize::Zeroize;

/// Handle to a TPM2-sealed key.
pub struct SealedKey {
    blob: Vec<u8>,
}

impl SealedKey {
    /// Wrap raw key material for TPM2 sealing (stub — real implementation in Part 9).
    pub fn seal(key_material: &mut [u8]) -> anyhow::Result<Self> {
        warn!("TPM sealing is currently a stub and not cryptographically secure");
        let blob = key_material.to_vec();
        key_material.zeroize();
        info!(
            blob_len = blob.len(),
            "key material prepared for TPM2 sealing"
        );
        Ok(Self { blob })
    }

    pub fn blob(&self) -> &[u8] {
        &self.blob
    }
}

impl Drop for SealedKey {
    fn drop(&mut self) {
        self.blob.zeroize();
    }
}
