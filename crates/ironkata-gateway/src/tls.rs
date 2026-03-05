#![allow(unsafe_code)]

use std::path::Path;
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};

use crate::error::{GatewayError, Result};

/// Build a rustls ServerConfig with mTLS (mutual TLS).
///
/// Requires a server certificate, private key, and CA certificate for
/// verifying client certificates.
pub fn build_server_config(
    cert_path: &Path,
    key_path: &Path,
    ca_path: &Path,
) -> Result<Arc<ServerConfig>> {
    // Load server certificate chain.
    let certs = load_certs(cert_path)?;

    // Load server private key.
    let key = load_private_key(key_path)?;

    // Load CA certificate for client verification.
    let mut root_store = RootCertStore::empty();
    let ca_certs = load_certs(ca_path)?;
    for cert in ca_certs {
        root_store
            .add(cert)
            .map_err(|e| GatewayError::TlsConfig(format!("add CA cert: {e}")))?;
    }

    // Build client certificate verifier — require valid client cert.
    let client_verifier = WebPkiClientVerifier::builder(Arc::new(root_store))
        .build()
        .map_err(|e| GatewayError::TlsConfig(format!("client verifier: {e}")))?;

    let mut config = ServerConfig::builder()
        .with_client_cert_verifier(client_verifier)
        .with_single_cert(certs, key)
        .map_err(|e| GatewayError::TlsConfig(format!("server config: {e}")))?;

    // ALPN protocols: prefer h2, fall back to http/1.1.
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    Ok(Arc::new(config))
}

/// Build a rustls ClientConfig for upstream proxy connections.
pub fn build_client_config(
    cert_path: &Path,
    key_path: &Path,
    ca_path: &Path,
) -> Result<Arc<ClientConfig>> {
    let certs = load_certs(cert_path)?;
    let key = load_private_key(key_path)?;

    let mut root_store = RootCertStore::empty();
    let ca_certs = load_certs(ca_path)?;
    for cert in ca_certs {
        root_store
            .add(cert)
            .map_err(|e| GatewayError::TlsConfig(format!("add CA cert: {e}")))?;
    }

    let config = ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_client_auth_cert(certs, key)
        .map_err(|e| GatewayError::TlsConfig(format!("client config: {e}")))?;

    Ok(Arc::new(config))
}

/// Extract tenant name from a client certificate's Common Name (CN).
///
/// Expected CN format: `<workload>.<tenant>.ironkata.local`
/// Returns the tenant component.
pub fn extract_tenant_from_cert(cert_der: &[u8]) -> Option<String> {
    let (_, cert) = x509_parser::parse_x509_certificate(cert_der).ok()?;

    // Find the CN (Common Name) attribute in the subject.
    for rdn in cert.subject().iter() {
        for attr in rdn.iter() {
            // OID 2.5.4.3 = id-at-commonName
            if attr.attr_type().to_id_string() == "2.5.4.3" {
                if let Ok(cn) = attr.as_str() {
                    // Parse "<workload>.<tenant>.ironkata.local"
                    let parts: Vec<&str> = cn.split('.').collect();
                    if parts.len() >= 3 {
                        return Some(parts[1].to_string());
                    }
                }
            }
        }
    }

    None
}

// ── Internal helpers ─────────────────────────────────────────────────

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let file = std::fs::File::open(path)
        .map_err(|e| GatewayError::TlsConfig(format!("open {}: {e}", path.display())))?;
    let mut reader = std::io::BufReader::new(file);

    let certs: std::result::Result<Vec<_>, _> = rustls_pemfile::certs(&mut reader).collect();
    certs.map_err(|e| GatewayError::TlsConfig(format!("parse certs {}: {e}", path.display())))
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let file = std::fs::File::open(path)
        .map_err(|e| GatewayError::TlsConfig(format!("open {}: {e}", path.display())))?;
    let mut reader = std::io::BufReader::new(file);

    rustls_pemfile::private_key(&mut reader)
        .map_err(|e| GatewayError::TlsConfig(format!("parse key {}: {e}", path.display())))?
        .ok_or_else(|| {
            GatewayError::TlsConfig(format!("no private key in {}", path.display()))
        })
}
