#![deny(unsafe_code)]

mod config;
mod interceptor;
mod services;

use tonic::transport::{Identity, Server, ServerTlsConfig};
use tracing::info;

use ironkata_proto::attestation::attestation_service_server::AttestationServiceServer;
use ironkata_proto::gateway::gateway_service_server::GatewayServiceServer;
use ironkata_proto::machine::machine_service_server::MachineServiceServer;
use ironkata_proto::network::network_service_server::NetworkServiceServer;
use ironkata_proto::resource::resource_service_server::ResourceServiceServer;
use ironkata_proto::secret::secret_service_server::SecretServiceServer;
use ironkata_proto::storage::storage_service_server::StorageServiceServer;
use ironkata_proto::tenant::tenant_service_server::TenantServiceServer;
use ironkata_proto::workload::workload_service_server::WorkloadServiceServer;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Install ring as the default TLS crypto provider. Both aws-lc-rs and ring
    // are compiled in (rustls default features), so we must explicitly pick one.
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .json()
        .init();

    info!("ironkata-api starting");

    // ── Load config ──────────────────────────────────────────────────────
    let cfg = config::ApiConfig::load("/etc/ironkata/api.yaml")
        .map_err(|e| anyhow::anyhow!("config: {e}"))?;

    info!(bind = %cfg.bind_addr, "configuration loaded");

    // ── Build TLS config ─────────────────────────────────────────────────
    let tls = build_tls_config(&cfg).await?;

    // ── Auth interceptor ─────────────────────────────────────────────────
    let dev_mode = tls.is_none();
    let auth_interceptor = interceptor::make_auth_interceptor(cfg.allowed_client_cns.clone(), dev_mode);

    // ── Resolve data root (dev override via IRONKATA_DATA_DIR) ───────────
    let data_root = std::env::var("IRONKATA_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/var/lib/ironkata"));

    // ── Initialize tenant manager ─────────────────────────────────────────
    let mut tenant_config = ironkata_tenant::config::TenantEngineConfig::default();
    tenant_config.state_dir = data_root.join("tenants");
    tenant_config.pki_dir = data_root.join("pki/tenants");
    let tenant_manager = std::sync::Arc::new(
        ironkata_tenant::TenantManager::new(tenant_config)
            .await
            .map_err(|e| anyhow::anyhow!("tenant manager: {e}"))?,
    );

    // ── Initialize resource scheduler ──────────────────────────────────────
    let mut scheduler_config = ironkata_scheduler::config::SchedulerConfig::default();
    if let Ok(cgroup_base) = std::env::var("IRONKATA_CGROUP_DIR") {
        scheduler_config.cgroup_root = std::path::PathBuf::from(cgroup_base);
    }
    let resource_scheduler = std::sync::Arc::new(
        ironkata_scheduler::ResourceScheduler::new(scheduler_config)
            .await
            .map_err(|e| anyhow::anyhow!("resource scheduler: {e}"))?,
    );

    // ── Initialize storage manager ──────────────────────────────────────
    let mut storage_config = ironkata_storage::StorageConfig::default();
    storage_config.tenant_data_dir = data_root.join("volumes");
    storage_config.virtiofsd_socket_dir = data_root.join("virtiofsd");
    storage_config.state_file = data_root.join("storage-state.json");
    let storage_manager = std::sync::Arc::new(
        ironkata_storage::StorageManager::new(storage_config)
            .await
            .map_err(|e| anyhow::anyhow!("storage manager: {e}"))?,
    );

    // ── Initialize runtime manager ──────────────────────────────────────
    let runtime_manager = std::sync::Arc::new(
        ironkata_runtime::runtime::RuntimeManager::new(ironkata_runtime::config::DragonballConfig::default())
            .await
            .map_err(|e| anyhow::anyhow!("runtime manager: {e}"))?,
    );
    runtime_manager.register_arc();

    // ── Initialize gateway rule engine ─────────────────────────────────
    let gateway_rule_engine = std::sync::Arc::new(
        ironkata_gateway::RuleEngine::standalone(),
    );

    // ── Initialize secrets / attestation ─────────────────────────────────
    let mut secrets_config = ironkata_secrets::config::SecretsConfig::default();
    secrets_config.token_signing_key_path = data_root.join("secrets/token.key");
    secrets_config.secret_store_dir = data_root.join("secrets");
    secrets_config.known_good_pcrs_dir = data_root.join("attestation");

    let policy_store = std::sync::Arc::new(
        ironkata_secrets::policy::PolicyStore::new(secrets_config.known_good_pcrs_dir.clone())
            .map_err(|e| anyhow::anyhow!("policy store: {e}"))?,
    );

    let token_signer = std::sync::Arc::new(
        ironkata_secrets::token::TokenSigner::load(
            &secrets_config.token_signing_key_path,
            &secrets_config,
        )
        .map_err(|e| anyhow::anyhow!("token signer: {e}"))?,
    );

    let token_cache = std::sync::Arc::new(
        ironkata_secrets::token::TokenCache::new(token_signer.clone()),
    );
    token_cache.spawn_cleanup();

    let attestation_verifier = std::sync::Arc::new(
        ironkata_secrets::AttestationVerifier::new(
            policy_store.clone(),
            token_signer,
            token_cache.clone(),
            secrets_config.max_attestation_attempts,
        ),
    );

    let secret_manager = std::sync::Arc::new(
        ironkata_secrets::SecretManager::new(secrets_config.clone(), token_cache)
            .await
            .map_err(|e| anyhow::anyhow!("secret manager: {e}"))?,
    );

    // ── Build gRPC server with all 9 services ────────────────────────────
    let machine_svc =
        MachineServiceServer::with_interceptor(services::machine::MachineServiceImpl, auth_interceptor.clone());
    let network_svc =
        NetworkServiceServer::with_interceptor(services::network::NetworkServiceImpl, auth_interceptor.clone());
    let workload_svc =
        WorkloadServiceServer::with_interceptor(services::workload::WorkloadServiceImpl::new(runtime_manager, tenant_manager.clone(), storage_manager.clone(), policy_store.clone(), dev_mode), auth_interceptor.clone());
    let tenant_svc =
        TenantServiceServer::with_interceptor(services::tenant::TenantServiceImpl::new(tenant_manager), auth_interceptor.clone());
    let resource_svc =
        ResourceServiceServer::with_interceptor(services::resource::ResourceServiceImpl::new(resource_scheduler), auth_interceptor.clone());
    let storage_svc =
        StorageServiceServer::with_interceptor(services::storage::StorageServiceImpl::new(storage_manager), auth_interceptor.clone());
    let gateway_svc =
        GatewayServiceServer::with_interceptor(services::gateway::GatewayServiceImpl::new(gateway_rule_engine), auth_interceptor.clone());
    let attestation_svc =
        AttestationServiceServer::with_interceptor(services::attestation::AttestationServiceImpl::new(attestation_verifier, policy_store, secrets_config.clone()), auth_interceptor.clone());
    let secret_svc =
        SecretServiceServer::with_interceptor(services::secret::SecretServiceImpl::new(secret_manager), auth_interceptor);

    info!(
        addr = %cfg.bind_addr,
        max_streams = cfg.max_concurrent_streams,
        "starting gRPC server"
    );

    let mut builder = Server::builder();

    // Apply TLS if certs were loaded successfully.
    if let Some(tls_config) = tls {
        builder = builder
            .tls_config(tls_config)
            .map_err(|e| anyhow::anyhow!("tls config: {e}"))?;
    }

    let router = builder
        .concurrency_limit_per_connection(cfg.max_concurrent_streams as usize)
        .add_service(machine_svc)
        .add_service(network_svc)
        .add_service(workload_svc)
        .add_service(tenant_svc)
        .add_service(resource_svc)
        .add_service(storage_svc)
        .add_service(gateway_svc)
        .add_service(attestation_svc)
        .add_service(secret_svc);

    // ── Graceful shutdown on SIGTERM ──────────────────────────────────────
    let shutdown = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler")
            .recv()
            .await;
        info!("received SIGTERM, shutting down gRPC server");
    };

    router
        .serve_with_shutdown(cfg.bind_addr, shutdown)
        .await
        .map_err(|e| anyhow::anyhow!("server: {e}"))?;

    info!("ironkata-api stopped");
    Ok(())
}

/// Load TLS certificates and build ServerTlsConfig.
/// Returns None if cert files don't exist (development mode).
async fn build_tls_config(cfg: &config::ApiConfig) -> anyhow::Result<Option<ServerTlsConfig>> {
    let cert_path = &cfg.tls_cert_path;
    let key_path = &cfg.tls_key_path;
    let ca_path = &cfg.ca_cert_path;

    // In development, TLS files may not exist — run without mTLS.
    if !cert_path.exists() || !key_path.exists() {
        tracing::warn!(
            ?cert_path,
            ?key_path,
            "TLS cert/key not found — running WITHOUT mTLS (dev mode only)"
        );
        return Ok(None);
    }

    let cert_pem = tokio::fs::read(cert_path)
        .await
        .map_err(|e| anyhow::anyhow!("read {}: {e}", cert_path.display()))?;

    let key_pem = tokio::fs::read(key_path)
        .await
        .map_err(|e| anyhow::anyhow!("read {}: {e}", key_path.display()))?;

    let identity = Identity::from_pem(cert_pem, key_pem);

    let mut tls_config = ServerTlsConfig::new().identity(identity);

    if ca_path.exists() {
        let ca_pem = tokio::fs::read(ca_path)
            .await
            .map_err(|e| anyhow::anyhow!("read {}: {e}", ca_path.display()))?;
        let client_ca = tonic::transport::Certificate::from_pem(ca_pem);
        tls_config = tls_config.client_ca_root(client_ca);
        info!("mTLS enabled with client CA verification");
    }

    Ok(Some(tls_config))
}
