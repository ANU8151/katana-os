use rcgen::{CertificateParams, KeyPair};
use tracing::info;

/// Per-tenant certificate authority for issuing mTLS certificates.
pub struct CertificateAuthority {
    key_pair: KeyPair,
    params: CertificateParams,
}

impl CertificateAuthority {
    /// Create a new self-signed root CA for a tenant.
    pub fn new_root(tenant_id: &str) -> anyhow::Result<Self> {
        let mut params = CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, format!("IronKata CA - {tenant_id}"));

        let key_pair = KeyPair::generate()?;

        info!(tenant_id, "root CA key pair generated");

        Ok(Self { key_pair, params })
    }

    /// Return a reference to the CA key pair.
    pub fn key_pair(&self) -> &KeyPair {
        &self.key_pair
    }

    /// Return a reference to the certificate parameters.
    pub fn params(&self) -> &CertificateParams {
        &self.params
    }
}
