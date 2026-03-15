use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use ed25519_dalek::{Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use tracing::{info, warn};
use uuid::Uuid;
use zeroize::Zeroize;

use crate::config::SecretsConfig;
use crate::error::{Result, SecretsError};

/// A verified attestation token.
#[derive(Debug, Clone)]
pub struct AttestationToken {
    pub id: String,
    pub tenant: String,
    pub workload: String,
    pub vm_id: String,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub pcr_fingerprint: [u8; 32],
    pub signature: Vec<u8>,
}

/// Serializable token claims for signing.
#[derive(Debug, Serialize, Deserialize)]
pub struct TokenClaims {
    pub jti: String,
    pub tenant: String,
    pub workload: String,
    pub vm_id: String,
    pub iat: i64,
    pub exp: i64,
    pub pcr_fp: String,
}

/// Ed25519 token signer and verifier.
pub struct TokenSigner {
    signing_key: SigningKey,
    verifying_key: VerifyingKey,
}

impl TokenSigner {
    /// Load or generate the Ed25519 signing key.
    pub fn load(key_path: &Path, _cfg: &SecretsConfig) -> Result<Self> {
        if key_path.exists() {
            // Load existing key.
            let mut key_bytes = std::fs::read(key_path)
                .map_err(|e| SecretsError::TokenInvalid(format!("read signing key: {e}")))?;

            let signing_key = if key_bytes.len() == 32 {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&key_bytes);
                let sk = SigningKey::from_bytes(&arr);
                arr.zeroize();
                sk
            } else {
                key_bytes.zeroize();
                // Key file is corrupted or wrong format — remove and regenerate.
                tracing::warn!(
                    ?key_path,
                    len = key_path.metadata().map(|m| m.len()).unwrap_or(0),
                    "token signing key has wrong length, regenerating"
                );
                let _ = std::fs::remove_file(key_path);
                let mut rng = rand::thread_rng();
                let sk = SigningKey::generate(&mut rng);
                std::fs::write(key_path, sk.to_bytes())?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        key_path,
                        std::fs::Permissions::from_mode(0o600),
                    );
                }
                info!("regenerated Ed25519 token signing key (replaced corrupted file)");
                sk
            };

            key_bytes.zeroize();
            let verifying_key = signing_key.verifying_key();

            info!("loaded Ed25519 token signing key");
            Ok(Self {
                signing_key,
                verifying_key,
            })
        } else {
            // Generate new key.
            let mut rng = rand::thread_rng();
            let signing_key = SigningKey::generate(&mut rng);
            let verifying_key = signing_key.verifying_key();

            // Persist key.
            if let Some(parent) = key_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(key_path, signing_key.to_bytes())?;

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(key_path, std::fs::Permissions::from_mode(0o600))?;
            }

            info!("generated new Ed25519 token signing key");
            Ok(Self {
                signing_key,
                verifying_key,
            })
        }
    }

    /// Issue a new attestation token.
    pub fn issue(
        &self,
        tenant: &str,
        workload: &str,
        vm_id: &str,
        pcr_fingerprint: [u8; 32],
        lifetime_secs: u64,
    ) -> Result<AttestationToken> {
        let now = Utc::now();
        let expires_at = now + Duration::seconds(lifetime_secs as i64);
        let id = Uuid::new_v4().to_string();

        let claims = TokenClaims {
            jti: id.clone(),
            tenant: tenant.to_string(),
            workload: workload.to_string(),
            vm_id: vm_id.to_string(),
            iat: now.timestamp(),
            exp: expires_at.timestamp(),
            pcr_fp: hex::encode(pcr_fingerprint),
        };

        let claims_json = serde_json::to_string(&claims)
            .map_err(|e| SecretsError::TokenInvalid(format!("serialize claims: {e}")))?;

        let signature = self.signing_key.sign(claims_json.as_bytes());

        Ok(AttestationToken {
            id,
            tenant: tenant.to_string(),
            workload: workload.to_string(),
            vm_id: vm_id.to_string(),
            issued_at: now,
            expires_at,
            pcr_fingerprint,
            signature: signature.to_bytes().to_vec(),
        })
    }

    /// Verify a token's signature and expiration.
    pub fn verify(&self, token: &AttestationToken) -> Result<()> {
        if Utc::now() > token.expires_at {
            return Err(SecretsError::TokenExpired {
                workload: token.workload.clone(),
            });
        }

        let claims = TokenClaims {
            jti: token.id.clone(),
            tenant: token.tenant.clone(),
            workload: token.workload.clone(),
            vm_id: token.vm_id.clone(),
            iat: token.issued_at.timestamp(),
            exp: token.expires_at.timestamp(),
            pcr_fp: hex::encode(token.pcr_fingerprint),
        };

        let claims_json = serde_json::to_string(&claims)
            .map_err(|e| SecretsError::TokenInvalid(format!("serialize claims: {e}")))?;

        let sig_bytes: [u8; 64] = token
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| SecretsError::TokenInvalid("invalid signature length".to_string()))?;

        let signature = ed25519_dalek::Signature::from_bytes(&sig_bytes);

        self.verifying_key
            .verify(claims_json.as_bytes(), &signature)
            .map_err(|e| SecretsError::TokenInvalid(format!("signature verification: {e}")))?;

        Ok(())
    }
}

/// In-memory cache of active attestation tokens.
pub struct TokenCache {
    valid_tokens: Arc<RwLock<HashMap<String, AttestationToken>>>,
    revoked: Arc<RwLock<HashSet<String>>>,
    token_signer: Arc<TokenSigner>,
}

impl TokenCache {
    pub fn new(token_signer: Arc<TokenSigner>) -> Self {
        Self {
            valid_tokens: Arc::new(RwLock::new(HashMap::new())),
            revoked: Arc::new(RwLock::new(HashSet::new())),
            token_signer,
        }
    }

    /// Insert a newly issued token.
    pub async fn insert(&self, token: AttestationToken) {
        let mut tokens = self.valid_tokens.write().await;
        tokens.insert(token.id.clone(), token);
    }

    /// Verify and retrieve a token by ID.
    pub async fn verify_and_get(&self, token_id: &str) -> Result<AttestationToken> {
        // Check revocation.
        let revoked = self.revoked.read().await;
        if revoked.contains(token_id) {
            return Err(SecretsError::TokenInvalid(format!(
                "token '{token_id}' has been revoked"
            )));
        }
        drop(revoked);

        let tokens = self.valid_tokens.read().await;
        let token = tokens
            .get(token_id)
            .ok_or_else(|| SecretsError::TokenInvalid(format!("token '{token_id}' not found")))?;

        // Verify expiration and signature.
        self.token_signer.verify(token)?;

        Ok(token.clone())
    }

    /// Revoke a token immediately.
    pub async fn revoke(&self, token_id: &str) {
        let mut revoked = self.revoked.write().await;
        revoked.insert(token_id.to_string());

        let mut tokens = self.valid_tokens.write().await;
        tokens.remove(token_id);

        warn!(token_id, "token revoked");
    }

    /// Remove expired tokens from cache. Should be called periodically.
    pub async fn cleanup_expired(&self) {
        let now = Utc::now();
        let mut tokens = self.valid_tokens.write().await;
        let before = tokens.len();
        tokens.retain(|_, t| t.expires_at > now);
        let removed = before - tokens.len();
        if removed > 0 {
            info!(removed, "cleaned up expired tokens");
        }
    }

    /// Find a token matching tenant+workload (for status queries).
    pub async fn find_by_workload(&self, tenant: &str, workload: &str) -> Option<AttestationToken> {
        let tokens = self.valid_tokens.read().await;
        tokens
            .values()
            .find(|t| t.tenant == tenant && t.workload == workload)
            .cloned()
    }

    /// Spawn a background cleanup task.
    pub fn spawn_cleanup(self: &Arc<Self>) {
        let cache = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                interval.tick().await;
                cache.cleanup_expired().await;
            }
        });
    }
}

/// Compute PCR fingerprint = SHA-256 of all PCR values sorted by index.
pub fn compute_pcr_fingerprint(pcr_values: &HashMap<u32, [u8; 32]>) -> [u8; 32] {
    let mut indices: Vec<u32> = pcr_values.keys().copied().collect();
    indices.sort();

    let mut hasher = Sha256::new();
    for idx in indices {
        if let Some(val) = pcr_values.get(&idx) {
            hasher.update(idx.to_le_bytes());
            hasher.update(val);
        }
    }

    hasher.finalize().into()
}
