#![deny(unsafe_code)]

mod ca_rotation;
mod config;
mod diagnostics;
mod events;
mod events_sink;
mod fanout;
mod interceptor;
mod rbac;
mod services;
mod tls_watch;
mod upgrade;

use std::sync::Arc;

use tonic::transport::{Identity, Server, ServerTlsConfig};
use tracing::info;

use katana_proto::attestation::attestation_service_server::AttestationServiceServer;
use katana_proto::gateway::gateway_service_server::GatewayServiceServer;
use katana_proto::machine::machine_service_server::MachineServiceServer;
use katana_proto::network::network_service_server::NetworkServiceServer;
use katana_proto::resource::resource_service_server::ResourceServiceServer;
use katana_proto::secret::secret_service_server::SecretServiceServer;
use katana_proto::storage::storage_service_server::StorageServiceServer;
use katana_proto::tenant::tenant_service_server::TenantServiceServer;
use katana_proto::workload::workload_service_server::WorkloadServiceServer;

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

    info!("katana-api starting");

    // ── Load config ──────────────────────────────────────────────────────
    let cfg = config::ApiConfig::load("/etc/katana/api.yaml")
        .map_err(|e| anyhow::anyhow!("config: {e}"))?;

    info!(bind = %cfg.bind_addr, "configuration loaded");

    // ── Kernel cmdline dev mode check ────────────────────────────────────
    // If katana.dev=1 is on the kernel cmdline, force dev mode regardless
    // of whether TLS certs exist on disk (state disk may have certs from a
    // previous production boot).
    let cmdline_dev = std::fs::read_to_string("/proc/cmdline")
        .unwrap_or_default()
        .split_whitespace()
        .any(|t| t == "katana.dev=1");

    // ── Build TLS config ─────────────────────────────────────────────────
    let tls = if cmdline_dev {
        tracing::warn!("katana.dev=1 on kernel cmdline — forcing dev mode (no mTLS)");
        None
    } else {
        build_tls_config(&cfg).await?
    };

    // ── Auth interceptor ─────────────────────────────────────────────────
    let dev_mode = cmdline_dev;
    let auth_interceptor =
        interceptor::make_auth_interceptor(cfg.allowed_client_cns.clone(), dev_mode);

    // ── Resolve data root (dev override via KATANA_DATA_DIR) ───────────
    let data_root = std::env::var("KATANA_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/var/lib/katana"));

    // ── Initialize tenant manager ─────────────────────────────────────────
    let tenant_config = katana_tenant::config::TenantEngineConfig {
        state_dir: data_root.join("tenants"),
        pki_dir: data_root.join("pki/tenants"),
        ..Default::default()
    };
    let tenant_manager = Arc::new(
        katana_tenant::TenantManager::new(tenant_config)
            .await
            .map_err(|e| anyhow::anyhow!("tenant manager: {e}"))?,
    );

    // ── Initialize resource scheduler ──────────────────────────────────────
    let mut scheduler_config = katana_scheduler::config::SchedulerConfig::default();
    if let Ok(cgroup_base) = std::env::var("KATANA_CGROUP_DIR") {
        scheduler_config.cgroup_root = std::path::PathBuf::from(cgroup_base);
    }
    let resource_scheduler = Arc::new(
        katana_scheduler::ResourceScheduler::new(scheduler_config)
            .await
            .map_err(|e| anyhow::anyhow!("resource scheduler: {e}"))?,
    );

    // ── Initialize storage manager ──────────────────────────────────────
    let storage_config = katana_storage::StorageConfig {
        tenant_data_dir: data_root.join("volumes"),
        virtiofsd_socket_dir: data_root.join("virtiofsd"),
        state_file: data_root.join("storage-state.json"),
        ..Default::default()
    };
    let storage_manager = Arc::new(
        katana_storage::StorageManager::new(storage_config)
            .await
            .map_err(|e| anyhow::anyhow!("storage manager: {e}"))?,
    );

    // ── Initialize runtime manager ──────────────────────────────────────
    let runtime_manager = Arc::new(
        katana_runtime::runtime::RuntimeManager::new(
            katana_runtime::config::DragonballConfig::default(),
        )
        .await
        .map_err(|e| anyhow::anyhow!("runtime manager: {e}"))?,
    );
    runtime_manager.register_arc();

    // ── Start controller runtime ──────────────────────────────────────────────
    let (dep_graph, resource_store) = {
        let mut ctrl_runtime = katana_controller::runtime::ControllerRuntime::new();
        ctrl_runtime.register(
            katana_controller::workload_controller::WorkloadController::new(Arc::clone(
                &runtime_manager,
            )),
        );
        ctrl_runtime.register(katana_controller::tenant_controller::TenantController::new(
            Arc::clone(&tenant_manager),
        ));
        ctrl_runtime.register(katana_controller::volume_controller::VolumeController::new(
            Arc::clone(&storage_manager),
        ));

        // ── Register platform network controllers ─────────────────────────────
        // Get the store reference first so we can:
        //  1. Pre-populate MachineConfig before controllers start.
        //  2. Pass the store to platform controllers (they read config live).
        let store = ctrl_runtime.store();

        // Load current machine config and push into the store so controllers
        // have config available on their first reconcile.
        if let Some(machine_spec) = std::fs::read_to_string("/etc/katana/config.yaml")
            .ok()
            .and_then(|yaml| {
                katana_common::machine_config::parse_machine_config(&yaml)
                    .ok()
                    .map(|c| c.machine)
            })
        {
            if let Ok(spec_json) = serde_json::to_value(&machine_spec) {
                store
                    .put(
                        katana_controller::ResourceKey::global("MachineConfig", "current"),
                        "Ready",
                        spec_json,
                    )
                    .await;
            }
        }

        let platform = katana_platform::detect();
        for c in platform.network_controllers(Arc::clone(&store)) {
            ctrl_runtime.register_boxed(c);
        }

        let graph = ctrl_runtime.dependency_graph();
        tokio::spawn(ctrl_runtime.run());
        (graph, store)
    };

    // ── Write initial built-in resources into the store ──────────────────────
    resource_store
        .put(
            katana_controller::ResourceKey::global("BootPhase", "current"),
            "Running",
            serde_json::json!({"phase": "Running"}),
        )
        .await;

    if let Ok(json) = std::fs::read_to_string("/run/katana/platform-info.json") {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&json) {
            resource_store
                .put(
                    katana_controller::ResourceKey::global("PlatformInfo", "current"),
                    "Ready",
                    val,
                )
                .await;
        }
    }

    // ── Initialize gateway rule engine ─────────────────────────────────
    let gateway_rule_engine = Arc::new(katana_gateway::RuleEngine::standalone());

    // ── Initialize secrets / attestation ─────────────────────────────────
    let secrets_config = katana_secrets::config::SecretsConfig {
        token_signing_key_path: data_root.join("secrets/token.key"),
        secret_store_dir: data_root.join("secrets"),
        known_good_pcrs_dir: data_root.join("attestation"),
        ..Default::default()
    };

    let policy_store = Arc::new(
        katana_secrets::policy::PolicyStore::new(secrets_config.known_good_pcrs_dir.clone())
            .map_err(|e| anyhow::anyhow!("policy store: {e}"))?,
    );

    let token_signer = Arc::new(
        katana_secrets::token::TokenSigner::load(
            &secrets_config.token_signing_key_path,
            &secrets_config,
        )
        .map_err(|e| anyhow::anyhow!("token signer: {e}"))?,
    );

    let token_cache = Arc::new(katana_secrets::token::TokenCache::new(token_signer.clone()));
    token_cache.spawn_cleanup();

    let attestation_verifier = Arc::new(katana_secrets::AttestationVerifier::new(
        policy_store.clone(),
        token_signer,
        token_cache.clone(),
        secrets_config.max_attestation_attempts,
    ));

    let secret_manager = Arc::new(
        katana_secrets::SecretManager::new(secrets_config.clone(), token_cache)
            .await
            .map_err(|e| anyhow::anyhow!("secret manager: {e}"))?,
    );

    // ── Build shared service impls ────────────────────────────────────────
    // ── Diagnostics controller (hysteresis-based health checks) ─────────────
    diagnostics::spawn(data_root.join("pki"));

    // Each impl wraps Arc<Manager>, so cloning is cheap.
    let event_bus = Arc::new(events::EventBus::new());
    event_bus.publish_phase("Running", "entered");

    // ── Events sink forwarder (wired after shutdown channel is created below) ─
    let fanout_pool = fanout::FanOutPool::new();
    let machine_impl = services::machine::MachineServiceImpl::new(
        Arc::clone(&event_bus),
        data_root.join("pki"),
        Arc::clone(&resource_store),
        fanout_pool.clone(),
    );
    let network_impl = services::network::NetworkServiceImpl;
    let workload_impl = services::workload::WorkloadServiceImpl::new(
        Arc::clone(&runtime_manager),
        Arc::clone(&tenant_manager),
        Arc::clone(&storage_manager),
        Arc::clone(&policy_store),
        dev_mode,
        Arc::clone(&resource_scheduler),
    );
    let tenant_impl = services::tenant::TenantServiceImpl::new(Arc::clone(&tenant_manager));
    let resource_impl = services::resource::ResourceServiceImpl::new(
        Arc::clone(&resource_scheduler),
        Arc::clone(&runtime_manager),
        Arc::clone(&tenant_manager),
        Arc::clone(&storage_manager),
    )
    .with_store(Arc::clone(&resource_store))
    .with_dep_graph(dep_graph.clone());
    let storage_impl = services::storage::StorageServiceImpl::new(Arc::clone(&storage_manager));
    let gateway_impl = services::gateway::GatewayServiceImpl::new(Arc::clone(&gateway_rule_engine));
    let attestation_impl = services::attestation::AttestationServiceImpl::new(
        Arc::clone(&attestation_verifier),
        Arc::clone(&policy_store),
        secrets_config.clone(),
    );
    let secret_impl = services::secret::SecretServiceImpl::new(Arc::clone(&secret_manager));

    // ── Internal Unix socket server (all services, no auth) ──────────────
    let sock_path_buf = std::env::var("KATANA_INTERNAL_SOCK")
        .unwrap_or_else(|_| "/run/katana/internal.sock".to_string());
    let sock_path = std::path::Path::new(&sock_path_buf);
    let _ = std::fs::remove_file(sock_path);
    if let Some(parent) = sock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut shutdown_rx1 = shutdown_rx.clone();
    let mut shutdown_rx2 = shutdown_rx.clone();
    let shutdown_rx3 = shutdown_rx.clone();

    // ── Events sink forwarder ─────────────────────────────────────────────────
    {
        let mc = katana_common::machine_config::parse_machine_config(
            &std::fs::read_to_string("/etc/katana/config.yaml").unwrap_or_default(),
        )
        .unwrap_or_default();
        if let Some(sink_cfg) = mc.machine.events_sink {
            let (_, bus_rx) = event_bus.subscribe();
            events_sink::spawn(bus_rx, sink_cfg, shutdown_rx);
        }
    }

    // SIGTERM listener
    let shutdown_tx2 = shutdown_tx.clone();
    tokio::spawn(async move {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler")
            .recv()
            .await;
        info!("received SIGTERM, shutting down");
        let _ = shutdown_tx2.send(true);
    });

    info!(
        addr = %cfg.bind_addr,
        max_streams = cfg.max_concurrent_streams,
        "starting gRPC servers (internal Unix + external TCP)"
    );

    // Duplicate impls for the internal server (each Arc::clone is O(1))
    let internal_fut = {
        // Build additional clones for the external server after this block
        let uds = tokio::net::UnixListener::bind(sock_path)
            .map_err(|e| anyhow::anyhow!("unix socket bind {}: {e}", sock_path.display()))?;
        let uds_stream = tokio_stream::wrappers::UnixListenerStream::new(uds);

        Server::builder()
            .add_service(MachineServiceServer::new(
                services::machine::MachineServiceImpl::new(
                    Arc::clone(&event_bus),
                    data_root.join("pki"),
                    Arc::clone(&resource_store),
                    fanout_pool.clone(),
                ),
            ))
            .add_service(NetworkServiceServer::new(
                services::network::NetworkServiceImpl,
            ))
            .add_service(WorkloadServiceServer::new(
                services::workload::WorkloadServiceImpl::new(
                    Arc::clone(&runtime_manager),
                    Arc::clone(&tenant_manager),
                    Arc::clone(&storage_manager),
                    Arc::clone(&policy_store),
                    dev_mode,
                    Arc::clone(&resource_scheduler),
                ),
            ))
            .add_service(TenantServiceServer::new(
                services::tenant::TenantServiceImpl::new(Arc::clone(&tenant_manager)),
            ))
            .add_service(ResourceServiceServer::new(
                services::resource::ResourceServiceImpl::new(
                    Arc::clone(&resource_scheduler),
                    Arc::clone(&runtime_manager),
                    Arc::clone(&tenant_manager),
                    Arc::clone(&storage_manager),
                )
                .with_store(Arc::clone(&resource_store))
                .with_dep_graph(dep_graph.clone()),
            ))
            .add_service(StorageServiceServer::new(
                services::storage::StorageServiceImpl::new(Arc::clone(&storage_manager)),
            ))
            .add_service(GatewayServiceServer::new(
                services::gateway::GatewayServiceImpl::new(Arc::clone(&gateway_rule_engine)),
            ))
            .add_service(AttestationServiceServer::new(
                services::attestation::AttestationServiceImpl::new(
                    Arc::clone(&attestation_verifier),
                    Arc::clone(&policy_store),
                    secrets_config.clone(),
                ),
            ))
            .add_service(SecretServiceServer::new(
                services::secret::SecretServiceImpl::new(Arc::clone(&secret_manager)),
            ))
            .serve_with_incoming_shutdown(uds_stream, async move {
                shutdown_rx1.changed().await.ok();
            })
    };

    // ── External TCP server (public services, mTLS interceptor) ──────────
    let external_fut = {
        let mut builder = Server::builder();

        if let Some(tls_config) = tls {
            builder = builder
                .tls_config(tls_config)
                .map_err(|e| anyhow::anyhow!("tls config: {e}"))?;
        }

        builder
            .concurrency_limit_per_connection(cfg.max_concurrent_streams as usize)
            .add_service(MachineServiceServer::with_interceptor(
                machine_impl,
                auth_interceptor.clone(),
            ))
            .add_service(NetworkServiceServer::with_interceptor(
                network_impl,
                auth_interceptor.clone(),
            ))
            .add_service(WorkloadServiceServer::with_interceptor(
                workload_impl,
                auth_interceptor.clone(),
            ))
            .add_service(TenantServiceServer::with_interceptor(
                tenant_impl,
                auth_interceptor.clone(),
            ))
            .add_service(ResourceServiceServer::with_interceptor(
                resource_impl,
                auth_interceptor.clone(),
            ))
            .add_service(StorageServiceServer::with_interceptor(
                storage_impl,
                auth_interceptor.clone(),
            ))
            .add_service(GatewayServiceServer::with_interceptor(
                gateway_impl,
                auth_interceptor.clone(),
            ))
            .add_service(AttestationServiceServer::with_interceptor(
                attestation_impl,
                auth_interceptor.clone(),
            ))
            .add_service(SecretServiceServer::with_interceptor(
                secret_impl,
                auth_interceptor,
            ))
            .serve_with_shutdown(cfg.bind_addr, async move {
                shutdown_rx2.changed().await.ok();
            })
    };

    // ── CA bootstrap HTTP endpoint (:9090) ───────────────────────────────
    // Serves two plain-HTTP endpoints so a remote operator can bootstrap a
    // fresh node without prior mTLS credentials:
    //
    //   GET  /ca.crt     → public CA cert for trust pinning
    //   POST /config     → apply machineconfig.yaml (maintenance mode only)
    //
    // Only the public CA cert and the config write path are exposed.
    // Private key material is never served here.
    {
        let ca_path = data_root.join("pki/ca.crt");
        let config_path = std::path::PathBuf::from("/etc/katana/config.yaml");
        let mut ca_shutdown = shutdown_rx3.clone();
        tokio::spawn(async move {
            serve_ca_bootstrap(ca_path, config_path, async move {
                let _ = ca_shutdown.changed().await;
            })
            .await;
        });
    }

    // Run both servers concurrently.
    tokio::try_join!(
        async {
            internal_fut
                .await
                .map_err(|e| anyhow::anyhow!("internal server: {e}"))
        },
        async {
            external_fut
                .await
                .map_err(|e| anyhow::anyhow!("external server: {e}"))
        },
    )?;

    // Signal events sink to drain and stop.
    let _ = shutdown_tx.send(true);

    info!("katana-api stopped");
    Ok(())
}

/// Bootstrap HTTP server on port 9090.
///
/// Routes (plain HTTP — no TLS):
///   `GET  /ca.crt`  → PEM CA cert for trust pinning.
///   `POST /config`  → Write machineconfig.yaml (maintenance mode only).
///                     Body: raw YAML.  Response: JSON `{"status":"applied"}`.
///
/// Only the public CA cert is served; key material is never exposed.
/// The config write endpoint is guarded by the maintenance mode flag so it
/// is disabled once the node is in normal operation.
async fn serve_ca_bootstrap(
    ca_path: std::path::PathBuf,
    config_path: std::path::PathBuf,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) {
    let addr: std::net::SocketAddr = "[::]:9090".parse().unwrap();
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!(error = %e, "CA bootstrap HTTP listener failed to bind :9090");
            return;
        }
    };
    tracing::info!("bootstrap HTTP: GET /ca.crt  POST /config (maintenance mode only)");

    let shutdown = std::pin::pin!(shutdown);
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            accept = listener.accept() => {
                match accept {
                    Ok((stream, peer)) => {
                        let ca_path = ca_path.clone();
                        let config_path = config_path.clone();
                        tokio::spawn(async move {
                            handle_bootstrap_request(stream, peer, ca_path, config_path).await;
                        });
                    }
                    Err(e) => tracing::warn!(error = %e, "CA bootstrap accept error"),
                }
            }
            _ = &mut shutdown => break,
        }
    }
}

async fn handle_bootstrap_request(
    stream: tokio::net::TcpStream,
    peer: std::net::SocketAddr,
    ca_path: std::path::PathBuf,
    config_path: std::path::PathBuf,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let mut buf_reader = BufReader::new(stream);

    // Read the request line.
    let mut request_line = String::new();
    if buf_reader.read_line(&mut request_line).await.is_err() {
        return;
    }
    let request_line = request_line.trim();

    // Parse method + path.
    let mut parts = request_line.splitn(3, ' ');
    let method = parts.next().unwrap_or("").to_uppercase();
    let path = parts.next().unwrap_or("/");

    // Read remaining headers, looking for Content-Length.
    let mut content_length: usize = 0;
    loop {
        let mut header_line = String::new();
        match buf_reader.read_line(&mut header_line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let header_line = header_line.trim();
        if header_line.is_empty() {
            break; // end of headers
        }
        let lower = header_line.to_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            content_length = rest.trim().parse().unwrap_or(0);
        }
    }

    let stream = buf_reader.into_inner();

    match (method.as_str(), path) {
        ("GET", "/ca.crt") | ("GET", "/") => {
            serve_ca_cert(stream, &ca_path).await;
        }
        ("POST", "/config") => {
            serve_apply_config(stream, &config_path, content_length, peer).await;
        }
        _ => {
            let mut stream = stream;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
        }
    }
}

async fn serve_ca_cert(mut stream: tokio::net::TcpStream, ca_path: &std::path::Path) {
    use tokio::io::AsyncWriteExt;
    let ca_pem = match tokio::fs::read_to_string(ca_path).await {
        Ok(s) => s,
        Err(_) => {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            return;
        }
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-pem-file\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        ca_pem.len(),
        ca_pem
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

async fn serve_apply_config(
    mut stream: tokio::net::TcpStream,
    config_path: &std::path::Path,
    content_length: usize,
    peer: std::net::SocketAddr,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Only accept in maintenance mode.
    if !std::path::Path::new("/run/katana/maintenance").exists() {
        let body = r#"{"status":"rejected","reason":"node is not in maintenance mode"}"#;
        let _ = stream
            .write_all(
                format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .as_bytes(),
            )
            .await;
        return;
    }

    // Guard against absurdly large bodies (max 1 MiB).
    const MAX_BODY: usize = 1024 * 1024;
    let read_len = content_length.min(MAX_BODY);
    let mut body_buf = vec![0u8; read_len];
    if read_len > 0 && stream.read_exact(&mut body_buf).await.is_err() {
        let _ = stream
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        return;
    }

    let yaml = String::from_utf8_lossy(&body_buf);

    // Validate the config YAML.
    match katana_common::machine_config::parse_machine_config(&yaml) {
        Ok(cfg) => {
            // Atomically write to /etc/katana/config.yaml.
            let tmp_path = config_path.with_extension("yaml.tmp");
            if let Some(parent) = config_path.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            if tokio::fs::write(&tmp_path, body_buf).await.is_err()
                || tokio::fs::rename(&tmp_path, config_path).await.is_err()
            {
                let body = r#"{"status":"error","reason":"failed to write config file"}"#;
                let _ = stream
                    .write_all(
                        format!(
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .as_bytes(),
                    )
                    .await;
                return;
            }
            // If machine.install.disk is set, signal katana-init to run the disk installer.
            if let Some(disk) = cfg.machine.install.disk {
                let _ = std::fs::write("/run/katana/install-pending", &disk);
                tracing::info!(
                    peer = %peer,
                    disk = %disk,
                    "install.disk set — disk installer triggered"
                );
            }
            tracing::info!(peer = %peer, config = %config_path.display(), "config applied via bootstrap endpoint");
            let body = r#"{"status":"applied"}"#;
            let _ = stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                )
                .await;
        }
        Err(e) => {
            let reason = e.to_string().replace('"', "'");
            let body = format!(r#"{{"status":"rejected","reason":"{reason}"}}"#);
            let _ = stream
                .write_all(
                    format!(
                        "HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                )
                .await;
        }
    }
}

/// Load TLS certificates and build ServerTlsConfig.
/// Returns None if cert files don't exist (development mode).
async fn build_tls_config(cfg: &config::ApiConfig) -> anyhow::Result<Option<ServerTlsConfig>> {
    let cert_path = &cfg.tls_cert_path;
    let key_path = &cfg.tls_key_path;
    let ca_path = &cfg.ca_cert_path;

    // TLS cert/key are mandatory in production.  Missing files means PKI
    // bootstrap failed or the state disk is wrong — fail loudly.
    if !cert_path.exists() || !key_path.exists() {
        return Err(anyhow::anyhow!(
            "TLS cert/key not found (cert={}, key={}) — \
             PKI bootstrap must complete before katana-api starts. \
             Use katana.dev=1 on the kernel cmdline to run without mTLS.",
            cert_path.display(),
            key_path.display(),
        ));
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
