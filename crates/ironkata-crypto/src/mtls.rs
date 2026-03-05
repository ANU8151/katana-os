use tracing::info;

/// Configuration for mutual TLS between IronKata components.
pub struct MtlsConfig {
    pub ca_cert_pem: String,
    pub server_cert_pem: String,
    pub server_key_pem: String,
}

impl MtlsConfig {
    pub fn log_status(&self) {
        info!(
            ca_len = self.ca_cert_pem.len(),
            cert_len = self.server_cert_pem.len(),
            "mTLS configuration loaded"
        );
    }
}
