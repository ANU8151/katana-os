#![allow(dead_code)]

use std::sync::Arc;

use tonic::transport::Channel;

use crate::config::NodeContext;
use crate::error::{KatanaError, Result};

use katana_proto::attestation::attestation_service_client::AttestationServiceClient;
use katana_proto::gateway::gateway_service_client::GatewayServiceClient;
use katana_proto::machine::machine_service_client::MachineServiceClient;
use katana_proto::network::network_service_client::NetworkServiceClient;
use katana_proto::resource::resource_service_client::ResourceServiceClient;
use katana_proto::secret::secret_service_client::SecretServiceClient;
use katana_proto::storage::storage_service_client::StorageServiceClient;
use katana_proto::tenant::tenant_service_client::TenantServiceClient;
use katana_proto::workload::workload_service_client::WorkloadServiceClient;

const CONNECT_RETRY_DELAYS: &[std::time::Duration] = &[
    std::time::Duration::from_millis(250),
    std::time::Duration::from_millis(500),
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(4),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
];

fn should_retry_connect_error(error: &tonic::transport::Error) -> bool {
    let msg = error.to_string().to_ascii_lowercase();
    msg.contains("connection refused")
        || msg.contains("connection reset")
        || msg.contains("connection closed")
        || msg.contains("error trying to connect")
        || msg.contains("tcp connect error")
        || msg.contains("transport error")
        || msg.contains("timed out")
}

pub(crate) async fn retry_connect<F, Fut>(
    endpoint: &str,
    reason_prefix: &str,
    mut connect: F,
) -> Result<Channel>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<Channel, tonic::transport::Error>>,
{
    let mut last_error = None;
    for (attempt, delay) in CONNECT_RETRY_DELAYS.iter().enumerate() {
        match connect().await {
            Ok(channel) => return Ok(channel),
            Err(e) if should_retry_connect_error(&e) => {
                last_error = Some(e.to_string());
                tokio::time::sleep(*delay).await;
            }
            Err(e) => {
                return Err(KatanaError::ConnectionFailed {
                    endpoint: endpoint.to_string(),
                    reason: format!("{reason_prefix}: {e}"),
                });
            }
        }

        if attempt + 1 == CONNECT_RETRY_DELAYS.len() {
            break;
        }
    }

    connect().await.map_err(|e| KatanaError::ConnectionFailed {
        endpoint: endpoint.to_string(),
        reason: format!(
            "{reason_prefix}: {}",
            last_error.unwrap_or_else(|| e.to_string())
        ),
    })
}

/// Build a gRPC channel with mTLS from a node context.
pub async fn build_channel(ctx: &NodeContext) -> Result<Channel> {
    let cert_pem = ctx.read_crt()?;
    let key_pem = ctx.read_key()?;
    let ca_pem = ctx.read_ca()?;

    let identity = tonic::transport::Identity::from_pem(cert_pem, key_pem);
    let ca = tonic::transport::Certificate::from_pem(ca_pem);

    let tls = tonic::transport::ClientTlsConfig::new()
        .identity(identity)
        .ca_certificate(ca);

    let endpoint = ctx.primary_endpoint().to_string();
    let endpoint_builder = Channel::from_shared(endpoint.clone())
        .map_err(|e| KatanaError::ConnectionFailed {
            endpoint: endpoint.clone(),
            reason: format!("invalid endpoint: {e}"),
        })?
        .tls_config(tls)
        .map_err(|e| KatanaError::ConnectionFailed {
            endpoint: endpoint.clone(),
            reason: format!("TLS config: {e}"),
        })?
        .connect_timeout(std::time::Duration::from_secs(10));
    let channel = retry_connect(&endpoint, "connect", || {
        let endpoint_builder = endpoint_builder.clone();
        async move { endpoint_builder.connect().await }
    })
    .await?;

    Ok(channel)
}

/// Aggregated gRPC client with all service stubs.
pub struct KatanaClient {
    pub machine: MachineServiceClient<Channel>,
    pub network: NetworkServiceClient<Channel>,
    pub workload: WorkloadServiceClient<Channel>,
    pub tenant: TenantServiceClient<Channel>,
    pub resource: ResourceServiceClient<Channel>,
    pub storage: StorageServiceClient<Channel>,
    pub gateway: GatewayServiceClient<Channel>,
    pub attestation: AttestationServiceClient<Channel>,
    pub secret: SecretServiceClient<Channel>,
}

impl KatanaClient {
    /// Create a new client connected to the given context.
    pub async fn new(ctx: &NodeContext) -> Result<Self> {
        let channel = build_channel(ctx).await?;
        Ok(Self {
            machine: MachineServiceClient::new(channel.clone()),
            network: NetworkServiceClient::new(channel.clone()),
            workload: WorkloadServiceClient::new(channel.clone()),
            tenant: TenantServiceClient::new(channel.clone()),
            resource: ResourceServiceClient::new(channel.clone()),
            storage: StorageServiceClient::new(channel.clone()),
            gateway: GatewayServiceClient::new(channel.clone()),
            attestation: AttestationServiceClient::new(channel.clone()),
            secret: SecretServiceClient::new(channel),
        })
    }

    /// Create a client connected to the internal Unix socket (Unix only).
    #[cfg(unix)]
    pub async fn from_unix_socket(path: &str) -> Result<Self> {
        let path = path.to_string();
        let endpoint = "unix:///run/katana/internal.sock";
        let endpoint_builder = tonic::transport::Endpoint::try_from("http://[::]:50051")
            .expect("valid dummy URI")
            .connect_timeout(std::time::Duration::from_secs(10));
        let connector_path = path.clone();
        let channel = retry_connect(endpoint, "connect", || {
            let path = connector_path.clone();
            let endpoint_builder = endpoint_builder.clone();
            async move {
                endpoint_builder
                    .connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
                        let p = path.clone();
                        async move {
                            let stream = tokio::net::UnixStream::connect(p).await.map_err(|e| {
                                Box::new(e) as Box<dyn std::error::Error + Send + Sync>
                            })?;
                            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                                hyper_util::rt::TokioIo::new(stream),
                            )
                        }
                    }))
                    .await
            }
        })
        .await
        .map_err(|e| KatanaError::ConnectionFailed {
            endpoint: endpoint.into(),
            reason: e.to_string(),
        })?;

        Ok(Self {
            machine: MachineServiceClient::new(channel.clone()),
            network: NetworkServiceClient::new(channel.clone()),
            workload: WorkloadServiceClient::new(channel.clone()),
            tenant: TenantServiceClient::new(channel.clone()),
            resource: ResourceServiceClient::new(channel.clone()),
            storage: StorageServiceClient::new(channel.clone()),
            gateway: GatewayServiceClient::new(channel.clone()),
            attestation: AttestationServiceClient::new(channel.clone()),
            secret: SecretServiceClient::new(channel),
        })
    }

    /// Create a client from an endpoint string with optional TLS overrides.
    ///
    /// - `http://`  → plain gRPC (dev-mode server)
    /// - `https://` → TLS; behaviour controlled by `tls`
    pub async fn from_endpoint(endpoint: &str, tls: &TlsOverride) -> Result<Self> {
        if endpoint.starts_with("https://") && tls.insecure {
            let channel = connect_insecure_tls_channel(endpoint, tls).await?;
            return Ok(Self::from_channel(channel));
        }

        let mut ep = Channel::from_shared(endpoint.to_string())
            .map_err(|e| KatanaError::ConnectionFailed {
                endpoint: endpoint.to_string(),
                reason: format!("invalid endpoint: {e}"),
            })?
            .connect_timeout(std::time::Duration::from_secs(10));

        if endpoint.starts_with("https://") {
            let tls_cfg = tls.build_client_tls()?;
            ep = ep
                .tls_config(tls_cfg)
                .map_err(|e| KatanaError::ConnectionFailed {
                    endpoint: endpoint.to_string(),
                    reason: format!("TLS config: {e}"),
                })?;
        }

        let channel = retry_connect(endpoint, "connect", || {
            let ep = ep.clone();
            async move { ep.connect().await }
        })
        .await?;

        Ok(Self::from_channel(channel))
    }

    fn from_channel(channel: Channel) -> Self {
        Self {
            machine: MachineServiceClient::new(channel.clone()),
            network: NetworkServiceClient::new(channel.clone()),
            workload: WorkloadServiceClient::new(channel.clone()),
            tenant: TenantServiceClient::new(channel.clone()),
            resource: ResourceServiceClient::new(channel.clone()),
            storage: StorageServiceClient::new(channel.clone()),
            gateway: GatewayServiceClient::new(channel.clone()),
            attestation: AttestationServiceClient::new(channel.clone()),
            secret: SecretServiceClient::new(channel),
        }
    }
}

#[derive(Debug)]
struct SkipServerVerification(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

async fn connect_insecure_tls_channel(endpoint: &str, tls: &TlsOverride) -> Result<Channel> {
    let uri: tonic::transport::Uri =
        endpoint
            .parse()
            .map_err(|e| KatanaError::ConnectionFailed {
                endpoint: endpoint.to_string(),
                reason: format!("invalid endpoint: {e}"),
            })?;
    let host = uri.host().ok_or_else(|| KatanaError::ConnectionFailed {
        endpoint: endpoint.to_string(),
        reason: "HTTPS endpoint has no host".into(),
    })?;
    let port = uri.port_u16().unwrap_or(443);
    let address = format!("{host}:{port}");
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|e| {
        KatanaError::ConnectionFailed {
            endpoint: endpoint.to_string(),
            reason: format!("invalid TLS server name: {e}"),
        }
    })?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| KatanaError::ConnectionFailed {
            endpoint: endpoint.to_string(),
            reason: format!("TLS protocol config: {e}"),
        })?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipServerVerification(provider)));

    let mut config =
        if let (Some(cert_pem), Some(key_pem)) = (&tls.client_cert_pem, &tls.client_key_pem) {
            let certs = rustls_pemfile::certs(&mut std::io::Cursor::new(cert_pem.as_bytes()))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| KatanaError::ConnectionFailed {
                    endpoint: endpoint.to_string(),
                    reason: format!("parse client certificate: {e}"),
                })?;
            let key = rustls_pemfile::private_key(&mut std::io::Cursor::new(key_pem.as_bytes()))
                .map_err(|e| KatanaError::ConnectionFailed {
                    endpoint: endpoint.to_string(),
                    reason: format!("parse client key: {e}"),
                })?
                .ok_or_else(|| KatanaError::ConnectionFailed {
                    endpoint: endpoint.to_string(),
                    reason: "client key PEM contains no private key".into(),
                })?;
            builder.with_client_auth_cert(certs, key).map_err(|e| {
                KatanaError::ConnectionFailed {
                    endpoint: endpoint.to_string(),
                    reason: format!("client identity: {e}"),
                }
            })?
        } else {
            builder.with_no_client_auth()
        };
    config.alpn_protocols = vec![b"h2".to_vec()];
    let config = Arc::new(config);
    let authority = uri
        .authority()
        .ok_or_else(|| KatanaError::ConnectionFailed {
            endpoint: endpoint.to_string(),
            reason: "HTTPS endpoint has no authority".into(),
        })?;
    let endpoint_builder = tonic::transport::Endpoint::from_shared(format!("http://{authority}"))
        .map_err(|e| KatanaError::ConnectionFailed {
            endpoint: endpoint.to_string(),
            reason: format!("connector endpoint: {e}"),
        })?
        .connect_timeout(std::time::Duration::from_secs(10));

    retry_connect(endpoint, "insecure TLS connect", || {
        let address = address.clone();
        let server_name = server_name.clone();
        let config = Arc::clone(&config);
        let endpoint_builder = endpoint_builder.clone();
        async move {
            endpoint_builder
                .connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
                    let address = address.clone();
                    let server_name = server_name.clone();
                    let config = Arc::clone(&config);
                    async move {
                        let tcp = tokio::net::TcpStream::connect(address).await?;
                        let tls = tokio_rustls::TlsConnector::from(config)
                            .connect(server_name, tcp)
                            .await?;
                        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                            hyper_util::rt::TokioIo::new(tls),
                        )
                    }
                }))
                .await
        }
    })
    .await
}

/// Connect to a TLS endpoint through an explicitly pinned CA and stable server
/// identity. A direct handshake is performed first so certificate failures are
/// reported instead of being collapsed into tonic's generic transport error.
pub(crate) async fn connect_pinned_tls_channel(
    endpoint: &str,
    ca_pem: &[u8],
    server_name: &'static str,
) -> Result<Channel> {
    let uri: tonic::transport::Uri =
        endpoint
            .parse()
            .map_err(|error| KatanaError::ConnectionFailed {
                endpoint: endpoint.to_string(),
                reason: format!("invalid endpoint: {error}"),
            })?;
    let host = uri.host().ok_or_else(|| KatanaError::ConnectionFailed {
        endpoint: endpoint.to_string(),
        reason: "HTTPS endpoint has no host".into(),
    })?;
    let port = uri.port_u16().unwrap_or(443);
    let address = format!("{host}:{port}");
    let server_name = rustls::pki_types::ServerName::try_from(server_name).map_err(|error| {
        KatanaError::ConnectionFailed {
            endpoint: endpoint.to_string(),
            reason: format!("invalid pinned TLS server name: {error}"),
        }
    })?;
    let mut roots = rustls::RootCertStore::empty();
    let certificates = rustls_pemfile::certs(&mut std::io::Cursor::new(ca_pem))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| KatanaError::ConnectionFailed {
            endpoint: endpoint.to_string(),
            reason: format!("parse pinned CA: {error}"),
        })?;
    if certificates.is_empty() {
        return Err(KatanaError::ConnectionFailed {
            endpoint: endpoint.to_string(),
            reason: "pinned CA PEM contains no certificates".into(),
        });
    }
    for certificate in certificates {
        roots
            .add(certificate)
            .map_err(|error| KatanaError::ConnectionFailed {
                endpoint: endpoint.to_string(),
                reason: format!("load pinned CA: {error}"),
            })?;
    }
    let mut config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let config = Arc::new(config);

    let tcp = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::net::TcpStream::connect(&address),
    )
    .await
    .map_err(|_| KatanaError::ConnectionFailed {
        endpoint: endpoint.to_string(),
        reason: "pinned TLS TCP connection timed out".into(),
    })?
    .map_err(|error| KatanaError::ConnectionFailed {
        endpoint: endpoint.to_string(),
        reason: format!("pinned TLS TCP connect: {error}"),
    })?;
    tokio_rustls::TlsConnector::from(Arc::clone(&config))
        .connect(server_name.clone(), tcp)
        .await
        .map_err(|error| KatanaError::ConnectionFailed {
            endpoint: endpoint.to_string(),
            reason: format!("pinned TLS certificate verification: {error}"),
        })?;

    let authority = uri
        .authority()
        .ok_or_else(|| KatanaError::ConnectionFailed {
            endpoint: endpoint.to_string(),
            reason: "HTTPS endpoint has no authority".into(),
        })?;
    let endpoint_builder = tonic::transport::Endpoint::from_shared(format!("http://{authority}"))
        .map_err(|error| KatanaError::ConnectionFailed {
            endpoint: endpoint.to_string(),
            reason: format!("connector endpoint: {error}"),
        })?
        .connect_timeout(std::time::Duration::from_secs(10));

    retry_connect(endpoint, "pinned TLS maintenance connect", || {
        let address = address.clone();
        let server_name = server_name.clone();
        let config = Arc::clone(&config);
        let endpoint_builder = endpoint_builder.clone();
        async move {
            endpoint_builder
                .connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
                    let address = address.clone();
                    let server_name = server_name.clone();
                    let config = Arc::clone(&config);
                    async move {
                        let tcp = tokio::net::TcpStream::connect(address).await?;
                        let tls = tokio_rustls::TlsConnector::from(config)
                            .connect(server_name, tcp)
                            .await?;
                        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                            hyper_util::rt::TokioIo::new(tls),
                        )
                    }
                }))
                .await
        }
    })
    .await
}

// ── TLS override ─────────────────────────────────────────────────────────────

/// TLS configuration for `--node https://` connections.
pub struct TlsOverride {
    /// Skip server-certificate verification (--insecure).
    pub insecure: bool,
    /// PEM CA cert for server verification (--ca).
    pub ca_pem: Option<String>,
    /// PEM client cert for mTLS (--cert).
    pub client_cert_pem: Option<String>,
    /// PEM client key for mTLS (--key).
    pub client_key_pem: Option<String>,
}

impl TlsOverride {
    pub fn none() -> Self {
        Self {
            insecure: false,
            ca_pem: None,
            client_cert_pem: None,
            client_key_pem: None,
        }
    }

    /// Build from CLI flags.
    pub fn from_flags(
        insecure: bool,
        ca: Option<&str>,
        cert: Option<&str>,
        key: Option<&str>,
    ) -> crate::error::Result<Self> {
        let ca_pem = ca.map(std::fs::read_to_string).transpose().map_err(|e| {
            KatanaError::ConnectionFailed {
                endpoint: String::new(),
                reason: format!("--ca: {e}"),
            }
        })?;
        let client_cert_pem = cert.map(std::fs::read_to_string).transpose().map_err(|e| {
            KatanaError::ConnectionFailed {
                endpoint: String::new(),
                reason: format!("--cert: {e}"),
            }
        })?;
        let client_key_pem = key.map(std::fs::read_to_string).transpose().map_err(|e| {
            KatanaError::ConnectionFailed {
                endpoint: String::new(),
                reason: format!("--key: {e}"),
            }
        })?;
        Ok(Self {
            insecure,
            ca_pem,
            client_cert_pem,
            client_key_pem,
        })
    }

    /// Build a `ClientTlsConfig` from this override.
    pub fn build_client_tls(&self) -> crate::error::Result<tonic::transport::ClientTlsConfig> {
        let mut cfg = tonic::transport::ClientTlsConfig::new();

        if self.insecure {
            return Err(KatanaError::ConnectionFailed {
                endpoint: String::new(),
                reason: "insecure TLS must use the dedicated rustls connector".into(),
            });
        } else if let Some(ref ca) = self.ca_pem {
            cfg = cfg.ca_certificate(tonic::transport::Certificate::from_pem(ca.as_bytes()));
        }

        if let (Some(cert), Some(key)) = (&self.client_cert_pem, &self.client_key_pem) {
            cfg = cfg.identity(tonic::transport::Identity::from_pem(cert, key));
        }

        Ok(cfg)
    }
}
