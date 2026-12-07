use thiserror::Error;

#[derive(Debug, Error)]
pub enum SecretsError {
    #[error("attestation failed for workload '{workload}': {reason}")]
    AttestationFailed { workload: String, reason: String },

    #[error(
        "PCR verification failed for workload '{workload}': PCR[{pcr}] expected={expected} got={got}"
    )]
    QuoteVerificationFailed {
        workload: String,
        pcr: u32,
        expected: String,
        got: String,
    },

    #[error("token expired for workload '{workload}'")]
    TokenExpired { workload: String },

    #[error("invalid token: {0}")]
    TokenInvalid(String),

    #[error("secret not found: tenant={tenant} name={name}")]
    SecretNotFound { tenant: String, name: String },

    #[error("access denied: workload '{workload}' may not access secret '{secret}'")]
    AccessDenied { workload: String, secret: String },

    #[error("TPM-backed secret sealing requires /dev/tpmrm0 and TPM2 tools; set KATANA_TPM_INSECURE_SOFTWARE_SEAL=1 only for debug/dev images")]
    SealingUnavailable,

    #[error("secret tenant and name must each be a single path component")]
    InvalidSecretName,

    #[error("seal failed for secret '{secret}': {reason}")]
    SealFailed { secret: String, reason: String },

    #[error("unseal failed for secret '{secret}': {reason}")]
    UnsealFailed { secret: String, reason: String },

    #[error("policy not found for tenant '{tenant}'")]
    PolicyNotFound { tenant: String },

    #[error("rotation failed for secret '{secret}': {reason}")]
    RotationFailed { secret: String, reason: String },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, SecretsError>;
