use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::config::SecretsConfig;
use crate::error::{Result, SecretsError};
use crate::policy::PolicyStore;
use crate::token::{compute_pcr_fingerprint, AttestationToken, TokenCache, TokenSigner};
use crate::tpm;

/// Raw TPM2 quote presented by a workload.
#[derive(Debug, Clone)]
pub struct TpmQuote {
    pub workload_id: String,
    pub tenant: String,
    pub vm_id: String,
    pub pcr_values: HashMap<u32, [u8; 32]>,
    pub quote_blob: Vec<u8>,
    pub signature: Vec<u8>,
    pub ak_cert_pem: String,
}

/// Rate limit tracker per workload.
struct RateLimit {
    attempts: u32,
    window_start: Instant,
}

/// TPM2-based attestation verifier.
pub struct AttestationVerifier {
    pub policy_store: Arc<PolicyStore>,
    pub token_signer: Arc<TokenSigner>,
    pub token_cache: Arc<TokenCache>,
    rate_limiter: Mutex<HashMap<String, RateLimit>>,
    max_attempts: u32,
}

impl AttestationVerifier {
    pub fn new(
        policy_store: Arc<PolicyStore>,
        token_signer: Arc<TokenSigner>,
        token_cache: Arc<TokenCache>,
        max_attempts: u32,
    ) -> Self {
        Self {
            policy_store,
            token_signer,
            token_cache,
            rate_limiter: Mutex::new(HashMap::new()),
            max_attempts,
        }
    }

    /// Verify a TPM2 quote and issue an attestation token.
    pub async fn verify_and_issue(
        &self,
        quote: TpmQuote,
        cfg: &SecretsConfig,
    ) -> Result<AttestationToken> {
        // 1. Rate limit check.
        self.rate_limit_check(&quote.workload_id).await?;

        // 2. Verify AK certificate (if TPM enabled, verify quote blob).
        if cfg.tpm_enabled && !quote.quote_blob.is_empty() {
            // Serialize PCR values for tpm2_checkquote.
            let mut pcr_data = Vec::new();
            let mut indices: Vec<u32> = quote.pcr_values.keys().copied().collect();
            indices.sort();
            for idx in &indices {
                if let Some(val) = quote.pcr_values.get(idx) {
                    pcr_data.extend_from_slice(val);
                }
            }

            let verified = tpm::verify_tpm2_quote(
                quote.ak_cert_pem.as_bytes(),
                &quote.quote_blob,
                &quote.signature,
                &pcr_data,
            )?;

            if !verified {
                return Err(SecretsError::AttestationFailed {
                    workload: quote.workload_id.clone(),
                    reason: "TPM2 quote verification failed".to_string(),
                });
            }
        }

        // 3. Verify nonce (replay protection).
        self.verify_nonce(&quote)?;

        // 4. Verify PCR values against policy.
        self.policy_store
            .verify_pcrs(&quote.tenant, &quote.workload_id, &quote.pcr_values)
            .await?;

        // 5. Compute PCR fingerprint.
        let pcr_fingerprint = compute_pcr_fingerprint(&quote.pcr_values);

        // 6. Issue token.
        let token = self.token_signer.issue(
            &quote.tenant,
            &quote.workload_id,
            &quote.vm_id,
            pcr_fingerprint,
            cfg.token_lifetime_secs,
        )?;

        // 7. Cache token.
        self.token_cache.insert(token.clone()).await;

        info!(
            tenant = %quote.tenant,
            workload = %quote.workload_id,
            token_id = %token.id,
            expires_in_secs = cfg.token_lifetime_secs,
            "attestation token issued"
        );

        Ok(token)
    }

    /// Rate limit check: max N attempts per 60 seconds per workload.
    async fn rate_limit_check(&self, workload_id: &str) -> Result<()> {
        let mut limiter = self.rate_limiter.lock().await;
        let now = Instant::now();

        let entry = limiter
            .entry(workload_id.to_string())
            .or_insert(RateLimit {
                attempts: 0,
                window_start: now,
            });

        // Reset window if more than 60 seconds elapsed.
        if now.duration_since(entry.window_start).as_secs() >= 60 {
            entry.attempts = 0;
            entry.window_start = now;
        }

        entry.attempts += 1;

        if entry.attempts > self.max_attempts {
            warn!(
                workload_id,
                attempts = entry.attempts,
                "attestation rate limit exceeded"
            );
            return Err(SecretsError::AttestationFailed {
                workload: workload_id.to_string(),
                reason: format!(
                    "rate limit exceeded: {} attempts in 60s (max {})",
                    entry.attempts, self.max_attempts
                ),
            });
        }

        Ok(())
    }

    /// Verify nonce to prevent replay attacks.
    /// Nonce = SHA-256(workload_id + vm_id + timestamp_rounded_to_60s).
    /// Valid window: current minute ± 1.
    fn verify_nonce(&self, quote: &TpmQuote) -> Result<()> {
        // In dev mode (empty quote blob), skip nonce verification.
        if quote.quote_blob.is_empty() {
            return Ok(());
        }

        let now = chrono::Utc::now().timestamp();
        let current_minute = now / 60;

        // Accept nonces from current minute ± 1.
        for offset in [-1i64, 0, 1] {
            let ts = (current_minute + offset) * 60;
            let mut hasher = Sha256::new();
            hasher.update(quote.workload_id.as_bytes());
            hasher.update(quote.vm_id.as_bytes());
            hasher.update(ts.to_le_bytes());
            let expected_nonce: [u8; 32] = hasher.finalize().into();

            // Check if quote_blob contains the expected nonce (first 32 bytes).
            if quote.quote_blob.len() >= 32 && quote.quote_blob[..32] == expected_nonce {
                return Ok(());
            }
        }

        Err(SecretsError::AttestationFailed {
            workload: quote.workload_id.clone(),
            reason: "nonce verification failed (possible replay attack)".to_string(),
        })
    }

    /// Revoke a token by ID.
    pub async fn revoke_token(&self, token_id: &str) -> Result<()> {
        self.token_cache.revoke(token_id).await;
        Ok(())
    }
}
