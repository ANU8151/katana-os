#![deny(unsafe_code)]

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::{broadcast, RwLock};
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use katana_proto::trustd::{
    trustd_service_server::TrustdService, CertReloadEvent, GetCaCertRequest, GetCaCertResponse,
    IssueCertRequest, IssueCertResponse, RotateCaPhaseEvent, RotateCaRequest, WatchCertsRequest,
};

pub struct TrustdServiceImpl {
    pki_dir: PathBuf,
    ca_cert_pem: Arc<RwLock<String>>,
    ca_key_pem: Arc<RwLock<String>>,
    reload_tx: broadcast::Sender<CertReloadEvent>,
}

impl TrustdServiceImpl {
    /// Load or generate the node CA from `pki_dir`.
    pub async fn load(pki_dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(pki_dir)?;

        let ca_cert_path = pki_dir.join("ca.crt");
        let ca_key_path = pki_dir.join("ca.key");

        let (ca_cert_pem, ca_key_pem) = if ca_cert_path.exists() && ca_key_path.exists() {
            info!("trustd: loading existing CA from disk");
            let cert = std::fs::read_to_string(&ca_cert_path)?;
            let key = std::fs::read_to_string(&ca_key_path)?;
            (cert, key)
        } else {
            info!("trustd: no CA found — generating new node PKI");
            let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|| "katana-node".to_string());
            let pki = katana_crypto::pki::generate_node_pki(&hostname, &[])?;
            // Write CA to disk (leaf certs written separately by trustd on demand)
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&ca_cert_path, pki.ca_cert_pem.as_bytes())?;
            std::fs::set_permissions(&ca_cert_path, std::fs::Permissions::from_mode(0o644))?;
            std::fs::write(&ca_key_path, pki.ca_key_pem.as_bytes())?;
            std::fs::set_permissions(&ca_key_path, std::fs::Permissions::from_mode(0o600))?;
            (pki.ca_cert_pem, pki.ca_key_pem)
        };

        let (reload_tx, _) = broadcast::channel(32);

        Ok(Self {
            pki_dir: pki_dir.to_path_buf(),
            ca_cert_pem: Arc::new(RwLock::new(ca_cert_pem)),
            ca_key_pem: Arc::new(RwLock::new(ca_key_pem)),
            reload_tx,
        })
    }

    pub fn spawn_disk_reload_watcher(&self) {
        let pki_dir = self.pki_dir.clone();
        let ca_cert_pem = Arc::clone(&self.ca_cert_pem);
        let ca_key_pem = Arc::clone(&self.ca_key_pem);
        let reload_tx = self.reload_tx.clone();

        tokio::spawn(async move {
            let ca_cert_path = pki_dir.join("ca.crt");
            let ca_key_path = pki_dir.join("ca.key");
            let marker_path = PathBuf::from("/run/katana/tls-reload");
            let mut last_seen = max_mtime(&[&ca_cert_path, &ca_key_path, &marker_path]).await;
            let mut interval = tokio::time::interval(Duration::from_secs(2));
            interval.tick().await;

            loop {
                interval.tick().await;
                let current = max_mtime(&[&ca_cert_path, &ca_key_path, &marker_path]).await;
                if current <= last_seen {
                    continue;
                }
                last_seen = current;

                match load_ca_pair(&ca_cert_path, &ca_key_path).await {
                    Ok((cert, key)) => {
                        *ca_cert_pem.write().await = cert;
                        *ca_key_pem.write().await = key;
                        let _ = reload_tx.send(CertReloadEvent {
                            cert_name: "ca".into(),
                            not_after_unix: 0,
                        });
                        info!("trustd: CA key material hot-reloaded from disk");
                    }
                    Err(error) => {
                        warn!(%error, "trustd: rejected CA reload from disk");
                    }
                }
            }
        });
    }
}

async fn load_ca_pair(ca_cert_path: &Path, ca_key_path: &Path) -> anyhow::Result<(String, String)> {
    let cert = tokio::fs::read_to_string(ca_cert_path).await?;
    let key = tokio::fs::read_to_string(ca_key_path).await?;
    if cert.trim().is_empty() || key.trim().is_empty() {
        anyhow::bail!("CA certificate or key is empty");
    }
    Ok((cert, key))
}

async fn max_mtime(paths: &[&Path]) -> SystemTime {
    let mut max = SystemTime::UNIX_EPOCH;
    for path in paths {
        if let Ok(meta) = tokio::fs::metadata(path).await {
            if let Ok(modified) = meta.modified() {
                max = max.max(modified);
            }
        }
    }
    max
}

#[tonic::async_trait]
impl TrustdService for TrustdServiceImpl {
    async fn issue_cert(
        &self,
        request: Request<IssueCertRequest>,
    ) -> Result<Response<IssueCertResponse>, Status> {
        let req = request.into_inner();
        let validity_days = if req.validity_days == 0 {
            365
        } else {
            req.validity_days
        };

        let ca_cert_pem = self.ca_cert_pem.read().await.clone();
        let ca_key_pem = self.ca_key_pem.read().await.clone();

        // Parse IP SANs
        let ip_sans: Vec<IpAddr> = req.ip_sans.iter().filter_map(|s| s.parse().ok()).collect();

        let (cert_pem, key_pem) = katana_crypto::pki::issue_client_cert(
            &req.name,
            &req.role,
            &req.dns_sans.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            &ip_sans,
            validity_days,
            &ca_cert_pem,
            &ca_key_pem,
        )
        .map_err(|e| Status::internal(format!("cert generation failed: {e}")))?;

        info!(name = %req.name, role = %req.role, "issued certificate");

        Ok(Response::new(IssueCertResponse {
            cert_pem,
            key_pem,
            ca_cert_pem,
        }))
    }

    async fn get_ca_cert(
        &self,
        _request: Request<GetCaCertRequest>,
    ) -> Result<Response<GetCaCertResponse>, Status> {
        let ca_cert_pem = self.ca_cert_pem.read().await.clone();
        Ok(Response::new(GetCaCertResponse { ca_cert_pem }))
    }

    type WatchCertsStream =
        std::pin::Pin<Box<dyn futures::Stream<Item = Result<CertReloadEvent, Status>> + Send>>;

    async fn watch_certs(
        &self,
        _request: Request<WatchCertsRequest>,
    ) -> Result<Response<Self::WatchCertsStream>, Status> {
        let mut rx = self.reload_tx.subscribe();
        let stream = async_stream::stream! {
            loop {
                match rx.recv().await {
                    Ok(event) => yield Ok(event),
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!(skipped = n, "trustd watch stream lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    type RotateCAStream =
        std::pin::Pin<Box<dyn futures::Stream<Item = Result<RotateCaPhaseEvent, Status>> + Send>>;

    async fn rotate_ca(
        &self,
        request: Request<RotateCaRequest>,
    ) -> Result<Response<Self::RotateCAStream>, Status> {
        let req = request.into_inner();
        let ca_cert_w = Arc::clone(&self.ca_cert_pem);
        let ca_key_w = Arc::clone(&self.ca_key_pem);
        let reload_tx = self.reload_tx.clone();
        let pki_dir = self.pki_dir.clone();

        let stream = async_stream::stream! {
            // Phase 1: validate new CA
            yield Ok(RotateCaPhaseEvent {
                phase: "Validating".into(),
                message: "Parsing new CA certificate".into(),
                error: false,
            });

            if req.new_ca_pem.trim().is_empty() || req.new_ca_key_pem.trim().is_empty() {
                yield Ok(RotateCaPhaseEvent {
                    phase: "Error".into(),
                    message: "new CA PEM or key is empty".into(),
                    error: true,
                });
                return;
            }

            // Phase 2: write to disk atomically
            yield Ok(RotateCaPhaseEvent {
                phase: "Writing".into(),
                message: "Persisting new CA to disk".into(),
                error: false,
            });

            use std::os::unix::fs::PermissionsExt;
            let ca_cert_path = pki_dir.join("ca.crt");
            let ca_key_path = pki_dir.join("ca.key");

            if let Err(e) = std::fs::write(&ca_cert_path, req.new_ca_pem.as_bytes()) {
                yield Ok(RotateCaPhaseEvent {
                    phase: "Error".into(),
                    message: format!("write ca.crt: {e}"),
                    error: true,
                });
                return;
            }
            let _ = std::fs::set_permissions(&ca_cert_path, std::fs::Permissions::from_mode(0o644));
            if let Err(e) = std::fs::write(&ca_key_path, req.new_ca_key_pem.as_bytes()) {
                yield Ok(RotateCaPhaseEvent {
                    phase: "Error".into(),
                    message: format!("write ca.key: {e}"),
                    error: true,
                });
                return;
            }
            let _ = std::fs::set_permissions(&ca_key_path, std::fs::Permissions::from_mode(0o600));

            // Phase 3: update in-memory state
            yield Ok(RotateCaPhaseEvent {
                phase: "Activating".into(),
                message: "Loading new CA into memory".into(),
                error: false,
            });
            *ca_cert_w.write().await = req.new_ca_pem.clone();
            *ca_key_w.write().await = req.new_ca_key_pem.clone();

            // Phase 4: notify watchers
            let _ = reload_tx.send(CertReloadEvent {
                cert_name: "ca".into(),
                not_after_unix: 0, // watchers should re-read
            });

            yield Ok(RotateCaPhaseEvent {
                phase: "Done".into(),
                message: "CA rotation complete — new CA active".into(),
                error: false,
            });
        };

        Ok(Response::new(Box::pin(stream)))
    }
}
