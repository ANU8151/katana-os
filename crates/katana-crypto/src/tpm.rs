use tracing::{info, warn};
use zeroize::Zeroize;

/// Handle to a TPM2-sealed key.
pub struct SealedKey {
    blob: Vec<u8>,
}

impl SealedKey {
    /// Wrap raw key material for TPM2 sealing (stub — real implementation in Part 9).
    pub fn seal(key_material: &mut [u8]) -> anyhow::Result<Self> {
        // SECURITY WARNING: This software TPM sealing sequence is an INSECURE STUB.
        // Key material is stored in plaintext memory — no TPM2 hardware binding,
        // no PCR policy, no NVRAM sealing.  Any process with memory access can
        // extract sealed keys.  Replace with a real tss2-esapi / ibmtss binding
        // before deploying in a production environment.
        warn!(
            "INSECURE STUB: TPM2 sealing is NOT cryptographically bound to hardware — \
             key material is stored in plaintext; do not use in production"
        );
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
