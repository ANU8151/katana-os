// Certificate hot-rotation support.
#![allow(dead_code)]
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, warn};

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::ResolvesServerCert;
use rustls::sign::CertifiedKey;

pub struct HotReloadingResolver {
    current: RwLock<Arc<CertifiedKey>>,
    cert_path: PathBuf,
    key_path: PathBuf,
}

impl std::fmt::Debug for HotReloadingResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotReloadingResolver")
            .field("cert_path", &self.cert_path)
            .field("key_path", &self.key_path)
            .finish()
    }
}

impl HotReloadingResolver {
    pub fn new(cert_path: PathBuf, key_path: PathBuf, initial: Arc<CertifiedKey>) -> Self {
        Self {
            current: RwLock::new(initial),
            cert_path,
            key_path,
        }
    }

    pub async fn reload(&self) -> anyhow::Result<()> {
        let cert_pem = tokio::fs::read(&self.cert_path).await?;
        let key_pem = tokio::fs::read(&self.key_path).await?;
        let ck = load_certified_key(&cert_pem, &key_pem)?;
        *self.current.write().await = Arc::new(ck);
        info!("TLS certificate hot-reloaded");
        Ok(())
    }
}

impl ResolvesServerCert for HotReloadingResolver {
    fn resolve(&self, _client_hello: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        // This is a sync trait; use blocking read
        Some(self.current.blocking_read().clone())
    }
}

fn load_certified_key(cert_pem: &[u8], key_pem: &[u8]) -> anyhow::Result<CertifiedKey> {
    use rustls_pemfile::{certs, private_key};
    use std::io::BufReader;

    let certs: Vec<CertificateDer<'static>> =
        certs(&mut BufReader::new(cert_pem)).collect::<Result<Vec<_>, _>>()?;

    let key: PrivateKeyDer<'static> = private_key(&mut BufReader::new(key_pem))?
        .ok_or_else(|| anyhow::anyhow!("no private key found"))?;

    let signing_key = rustls::crypto::ring::sign::any_supported_type(&key)
        .map_err(|e| anyhow::anyhow!("unsupported key: {e:?}"))?;

    Ok(CertifiedKey::new(certs, signing_key))
}

/// Create a hot-reloading cert resolver and spawn a background task to reload every 30s.
pub fn watch_cert(
    cert_path: PathBuf,
    key_path: PathBuf,
    initial_cert: Vec<u8>,
    initial_key: Vec<u8>,
) -> anyhow::Result<Arc<HotReloadingResolver>> {
    let ck = load_certified_key(&initial_cert, &initial_key)?;
    let resolver = Arc::new(HotReloadingResolver::new(cert_path, key_path, Arc::new(ck)));

    let r2 = Arc::clone(&resolver);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
        interval.tick().await; // skip first immediate tick
        loop {
            interval.tick().await;
            if let Err(e) = r2.reload().await {
                warn!(error = %e, "TLS cert reload failed");
            }
        }
    });

    Ok(resolver)
}
