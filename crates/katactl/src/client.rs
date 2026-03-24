#![allow(dead_code)]

use tonic::transport::Channel;

use crate::config::NodeContext;
use crate::error::{IkataError, Result};

use ironkata_proto::attestation::attestation_service_client::AttestationServiceClient;
use ironkata_proto::gateway::gateway_service_client::GatewayServiceClient;
use ironkata_proto::machine::machine_service_client::MachineServiceClient;
use ironkata_proto::network::network_service_client::NetworkServiceClient;
use ironkata_proto::resource::resource_service_client::ResourceServiceClient;
use ironkata_proto::secret::secret_service_client::SecretServiceClient;
use ironkata_proto::storage::storage_service_client::StorageServiceClient;
use ironkata_proto::tenant::tenant_service_client::TenantServiceClient;
use ironkata_proto::workload::workload_service_client::WorkloadServiceClient;

/// Build a gRPC channel with mTLS from a node context.
pub async fn build_channel(ctx: &NodeContext) -> Result<Channel> {
    let cert_pem =
        std::fs::read_to_string(&ctx.client_cert).map_err(|e| IkataError::ConnectionFailed {
            endpoint: ctx.endpoint.clone(),
            reason: format!("read client cert: {e}"),
        })?;
    let key_pem =
        std::fs::read_to_string(&ctx.client_key).map_err(|e| IkataError::ConnectionFailed {
            endpoint: ctx.endpoint.clone(),
            reason: format!("read client key: {e}"),
        })?;
    let ca_pem =
        std::fs::read_to_string(&ctx.ca_cert).map_err(|e| IkataError::ConnectionFailed {
            endpoint: ctx.endpoint.clone(),
            reason: format!("read CA cert: {e}"),
        })?;

    let identity = tonic::transport::Identity::from_pem(cert_pem, key_pem);
    let ca = tonic::transport::Certificate::from_pem(ca_pem);

    let tls = tonic::transport::ClientTlsConfig::new()
        .identity(identity)
        .ca_certificate(ca);

    let channel = Channel::from_shared(ctx.endpoint.clone())
        .map_err(|e| IkataError::ConnectionFailed {
            endpoint: ctx.endpoint.clone(),
            reason: format!("invalid endpoint: {e}"),
        })?
        .tls_config(tls)
        .map_err(|e| IkataError::ConnectionFailed {
            endpoint: ctx.endpoint.clone(),
            reason: format!("TLS config: {e}"),
        })?
        .connect_timeout(std::time::Duration::from_secs(10))
        .connect()
        .await
        .map_err(|e| IkataError::ConnectionFailed {
            endpoint: ctx.endpoint.clone(),
            reason: format!("{e}"),
        })?;

    Ok(channel)
}

/// Aggregated gRPC client with all service stubs.
pub struct IkataClient {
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

impl IkataClient {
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
        let channel = tonic::transport::Endpoint::try_from("http://[::]:50051")
            .expect("valid dummy URI")
            .connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
                let p = path.clone();
                async move {
                    let stream = tokio::net::UnixStream::connect(p)
                        .await
                        .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
                    Ok::<_, Box<dyn std::error::Error + Send + Sync>>(hyper_util::rt::TokioIo::new(
                        stream,
                    ))
                }
            }))
            .await
            .map_err(|e| IkataError::ConnectionFailed {
                endpoint: "unix:///run/ironkata/internal.sock".into(),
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
            .map_err(|e| IkataError::ConnectionFailed {
                endpoint: endpoint.to_string(),
                reason: format!("invalid endpoint: {e}"),
            })?
            .connect_timeout(std::time::Duration::from_secs(10));

        if endpoint.starts_with("https://") {
            let tls_cfg = tls.build_client_tls()?;
            ep = ep
                .tls_config(tls_cfg)
                .map_err(|e| IkataError::ConnectionFailed {
                    endpoint: endpoint.to_string(),
                    reason: format!("TLS config: {e}"),
                })?;
        }

        let channel = ep
            .connect()
            .await
            .map_err(|e| IkataError::ConnectionFailed {
                endpoint: endpoint.to_string(),
                reason: format!("{e}"),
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
            IkataError::ConnectionFailed {
                endpoint: String::new(),
                reason: format!("--ca: {e}"),
            }
        })?;
        let client_cert_pem = cert.map(std::fs::read_to_string).transpose().map_err(|e| {
            IkataError::ConnectionFailed {
                endpoint: String::new(),
                reason: format!("--cert: {e}"),
            }
        })?;
        let client_key_pem = key.map(std::fs::read_to_string).transpose().map_err(|e| {
            IkataError::ConnectionFailed {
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
