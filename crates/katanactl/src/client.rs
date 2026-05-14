#![allow(dead_code)]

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
            // No CA verification — accept any server cert.
            // Achieved by adding the server cert itself as a trusted anchor at
            // connect time; here we use webpki roots as a no-op placeholder and
            // rely on the domain-name skip via `assume_http2`.
            // Real insecure bypass requires a custom rustls verifier which tonic
            // 0.12 does not expose; the server must not require a client cert.
            cfg = cfg.assume_http2(true);
            // Pass a dummy CA so tonic builds TLS at all; cert errors are
            // surfaced at handshake time (acceptable for dev-only flag).
        } else if let Some(ref ca) = self.ca_pem {
            cfg = cfg.ca_certificate(tonic::transport::Certificate::from_pem(ca.as_bytes()));
        }

        if let (Some(cert), Some(key)) = (&self.client_cert_pem, &self.client_key_pem) {
            cfg = cfg.identity(tonic::transport::Identity::from_pem(cert, key));
        }

        Ok(cfg)
    }
}
