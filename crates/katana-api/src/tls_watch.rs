// Certificate hot-rotation support for tonic servers.
//
// Tonic 0.12 exposes only static ServerTlsConfig, so katana-api accepts TCP
// sockets itself, applies tokio-rustls per connection, and feeds the wrapped
// streams into tonic. The rustls server config is stable; only the cert
// resolver's in-memory key pointer rotates.
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use futures::Stream;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ResolvesServerCert, WebPkiClientVerifier};
use rustls::sign::CertifiedKey;
use rustls::{RootCertStore, ServerConfig};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;
use tonic::transport::server::{Connected, TcpConnectInfo};
use tracing::{debug, info, warn};

#[derive(Clone)]
pub struct TlsIncomingConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub client_ca_path: Option<PathBuf>,
    pub require_client_auth: bool,
    pub reload_marker_path: Option<PathBuf>,
}

pub struct HotReloadingResolver {
    current: RwLock<Arc<CertifiedKey>>,
    cert_path: PathBuf,
    key_path: PathBuf,
}

pub struct ReloadingServerConfig {
    current: RwLock<Arc<ServerConfig>>,
    cfg: TlsIncomingConfig,
}

impl ReloadingServerConfig {
    async fn load(cfg: TlsIncomingConfig) -> anyhow::Result<Arc<Self>> {
        let server_config = build_server_config_once(&cfg).await?;
        Ok(Arc::new(Self {
            current: RwLock::new(Arc::new(server_config)),
            cfg,
        }))
    }

    fn acceptor(&self) -> TlsAcceptor {
        let current = self
            .current
            .read()
            .map(|current| Arc::clone(&current))
            .unwrap_or_else(|_| {
                warn!("TLS server config lock poisoned; using no-op panic-resistant fallback");
                Arc::new(
                    ServerConfig::builder()
                        .with_no_client_auth()
                        .with_cert_resolver(Arc::new(EmptyResolver)),
                )
            });
        TlsAcceptor::from(current)
    }

    async fn reload(&self) -> anyhow::Result<()> {
        let server_config = build_server_config_once(&self.cfg).await?;
        let mut current = self
            .current
            .write()
            .map_err(|_| anyhow::anyhow!("TLS server config lock poisoned"))?;
        *current = Arc::new(server_config);
        info!("TLS server config hot-swapped");
        Ok(())
    }
}

#[derive(Debug)]
struct EmptyResolver;

impl ResolvesServerCert for EmptyResolver {
    fn resolve(&self, _client_hello: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        None
    }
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
    pub async fn load(cert_path: PathBuf, key_path: PathBuf) -> anyhow::Result<Arc<Self>> {
        let certified_key = load_certified_key_from_disk(&cert_path, &key_path).await?;
        Ok(Arc::new(Self {
            current: RwLock::new(Arc::new(certified_key)),
            cert_path,
            key_path,
        }))
    }
}

impl ResolvesServerCert for HotReloadingResolver {
    fn resolve(&self, _client_hello: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        match self.current.read() {
            Ok(current) => Some(Arc::clone(&current)),
            Err(error) => {
                warn!(%error, "TLS resolver lock poisoned");
                None
            }
        }
    }
}

pub async fn build_reloadable_server_config(
    cfg: TlsIncomingConfig,
) -> anyhow::Result<Arc<ReloadingServerConfig>> {
    let runtime = ReloadingServerConfig::load(cfg).await?;
    spawn_reload_watcher(Arc::clone(&runtime));
    Ok(runtime)
}

async fn build_server_config_once(cfg: &TlsIncomingConfig) -> anyhow::Result<ServerConfig> {
    let resolver = HotReloadingResolver::load(cfg.cert_path.clone(), cfg.key_path.clone()).await?;

    let mut server_config = if cfg.require_client_auth {
        let ca_path = cfg
            .client_ca_path
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("client CA path required for mTLS"))?;
        let roots = load_root_store(ca_path).await?;
        let verifier = WebPkiClientVerifier::builder(Arc::new(roots))
            .build()
            .map_err(|e| anyhow::anyhow!("build client CA verifier: {e}"))?;
        info!(ca = %ca_path.display(), "mTLS enabled with client CA verification");
        ServerConfig::builder()
            .with_client_cert_verifier(verifier)
            .with_cert_resolver(resolver)
    } else {
        ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(resolver)
    };
    server_config.alpn_protocols = vec![b"h2".to_vec()];

    Ok(server_config)
}

pub struct TlsIncoming {
    listener: TcpListener,
    config: Arc<ReloadingServerConfig>,
    pending: Option<Pin<Box<dyn std::future::Future<Output = Option<TlsIo>> + Send>>>,
}

impl TlsIncoming {
    pub fn new(listener: TcpListener, config: Arc<ReloadingServerConfig>) -> Self {
        Self {
            listener,
            config,
            pending: None,
        }
    }
}

impl Stream for TlsIncoming {
    type Item = Result<TlsIo, io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        loop {
            if let Some(fut) = this.pending.as_mut() {
                match fut.as_mut().poll(cx) {
                    Poll::Ready(Some(io)) => {
                        this.pending = None;
                        return Poll::Ready(Some(Ok(io)));
                    }
                    Poll::Ready(None) => {
                        this.pending = None;
                        continue;
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }

            match this.listener.poll_accept(cx) {
                Poll::Ready(Ok((stream, peer_addr))) => {
                    let local_addr = stream.local_addr().ok();
                    let acceptor = this.config.acceptor();
                    this.pending = Some(Box::pin(async move {
                        match acceptor.accept(stream).await {
                            Ok(stream) => Some(TlsIo {
                                inner: stream,
                                connect_info: TcpConnectInfo {
                                    local_addr,
                                    remote_addr: Some(peer_addr),
                                },
                            }),
                            Err(error) => {
                                warn!(%error, %peer_addr, "TLS handshake failed");
                                None
                            }
                        }
                    }));
                }
                Poll::Ready(Err(error)) => {
                    warn!(%error, "TCP accept failed");
                    this.pending = Some(Box::pin(async {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        None
                    }));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

pub struct TlsIo {
    inner: TlsStream<TcpStream>,
    connect_info: TcpConnectInfo,
}

impl Connected for TlsIo {
    type ConnectInfo = TcpConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.connect_info.clone()
    }
}

impl AsyncRead for TlsIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for TlsIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

fn spawn_reload_watcher(config: Arc<ReloadingServerConfig>) {
    tokio::spawn(async move {
        let mut last_seen = max_mtime(&config.cfg).await;
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.tick().await;
        loop {
            interval.tick().await;
            let current = max_mtime(&config.cfg).await;
            if current <= last_seen {
                continue;
            }
            last_seen = current;
            match config.reload().await {
                Ok(()) => debug!("TLS reload watcher applied updated server config"),
                Err(error) => warn!(%error, "TLS reload watcher rejected updated server config"),
            }
        }
    });
}

async fn max_mtime(cfg: &TlsIncomingConfig) -> SystemTime {
    let mut max = SystemTime::UNIX_EPOCH;
    for path in [
        Some(&cfg.cert_path),
        Some(&cfg.key_path),
        cfg.client_ca_path.as_ref(),
        cfg.reload_marker_path.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Ok(meta) = tokio::fs::metadata(path).await {
            if let Ok(modified) = meta.modified() {
                max = max.max(modified);
            }
        }
    }
    max
}

async fn load_certified_key_from_disk(
    cert_path: &Path,
    key_path: &Path,
) -> anyhow::Result<CertifiedKey> {
    let cert_pem = tokio::fs::read(cert_path)
        .await
        .with_context(|| format!("read {}", cert_path.display()))?;
    let key_pem = tokio::fs::read(key_path)
        .await
        .with_context(|| format!("read {}", key_path.display()))?;
    load_certified_key(&cert_pem, &key_pem)
}

fn load_certified_key(cert_pem: &[u8], key_pem: &[u8]) -> anyhow::Result<CertifiedKey> {
    use rustls_pemfile::{certs, private_key};
    use std::io::BufReader;

    let certs: Vec<CertificateDer<'static>> =
        certs(&mut BufReader::new(cert_pem)).collect::<Result<Vec<_>, _>>()?;
    if certs.is_empty() {
        anyhow::bail!("no certificate found");
    }

    let key: PrivateKeyDer<'static> = private_key(&mut BufReader::new(key_pem))?
        .ok_or_else(|| anyhow::anyhow!("no private key found"))?;

    let signing_key = rustls::crypto::ring::sign::any_supported_type(&key)
        .map_err(|e| anyhow::anyhow!("unsupported private key: {e:?}"))?;

    Ok(CertifiedKey::new(certs, signing_key))
}

async fn load_root_store(ca_path: &Path) -> anyhow::Result<RootCertStore> {
    use rustls_pemfile::certs;
    use std::io::BufReader;

    let ca_pem = tokio::fs::read(ca_path)
        .await
        .with_context(|| format!("read {}", ca_path.display()))?;
    let ca_certs: Vec<CertificateDer<'static>> =
        certs(&mut BufReader::new(ca_pem.as_slice())).collect::<Result<Vec<_>, _>>()?;
    let mut roots = RootCertStore::empty();
    let (accepted, rejected) = roots.add_parsable_certificates(ca_certs);
    if accepted == 0 {
        anyhow::bail!(
            "no valid CA certificates accepted from {} (rejected={rejected})",
            ca_path.display()
        );
    }
    Ok(roots)
}
