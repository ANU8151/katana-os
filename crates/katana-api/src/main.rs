#![deny(unsafe_code)]

mod ca_rotation;
mod certs;
mod config;
mod diagnostics;
mod events;
mod events_sink;
mod fanout;
mod interceptor;
mod maintenance;
mod rbac;
mod services;
mod tls_watch;
mod upgrade;
mod workload_drain;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;
use tracing::info;

use katana_proto::attestation::attestation_service_server::AttestationServiceServer;
use katana_proto::gateway::gateway_service_server::GatewayServiceServer;
use katana_proto::machine::machine_service_server::MachineServiceServer;
use katana_proto::maintenance::maintenance_service_server::MaintenanceServiceServer;
use katana_proto::network::network_service_server::NetworkServiceServer;
use katana_proto::resource::resource_service_server::ResourceServiceServer;
use katana_proto::secret::secret_service_server::SecretServiceServer;
use katana_proto::storage::storage_service_server::StorageServiceServer;
use katana_proto::tenant::tenant_service_server::TenantServiceServer;
use katana_proto::workload::workload_service_server::WorkloadServiceServer;

fn main() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run());
    // The server has completed its shutdown. Background diagnostics and
    // controller I/O must not indefinitely delay a supervised API restart
    // or the final host shutdown after the workload drain acknowledgement.
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    result
}

async fn run() -> anyhow::Result<()> {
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

    let external_bind_addr = wildcard_bind_addr(cfg.bind_addr);
    if external_bind_addr != cfg.bind_addr {
        tracing::warn!(
            configured = %cfg.bind_addr,
            effective = %external_bind_addr,
            "configured katana-api bind address targets a scoped interface; forcing wildcard bind for link-flap resilience"
        );
    }

    info!(bind = %external_bind_addr, "configuration loaded");

    // ── Resolve data root (dev override via KATANA_DATA_DIR) ───────────
    let data_root = std::env::var("KATANA_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/var/lib/katana"));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Bind maintenance discovery and TLS endpoints before heavier API setup.
    // Plain discovery returns only the temporary CA; all mutations require a
    // client that verified that CA on the TLS endpoint.
    let maintenance_handle =
        spawn_maintenance_server(data_root.clone(), shutdown_rx.clone()).await?;

    // ── Kernel cmdline / env dev mode check ─────────────────────────────
    // Dev mode is enabled when:
    //   • `katana.dev=1` is present on the kernel cmdline  (production gate)
    //   • `KATANA_DEV=1` env var is set                    (test / local gate)
    let cmdline_dev = std::fs::read_to_string("/proc/cmdline")
        .unwrap_or_default()
        .split_whitespace()
        .any(|t| t == "katana.dev=1")
        || std::env::var("KATANA_DEV").as_deref() == Ok("1");

    // ── Build TLS config ─────────────────────────────────────────────────
    let tls = if cmdline_dev {
        tracing::warn!("dev mode active (katana.dev=1 or KATANA_DEV=1) — no mTLS");
        None
    } else {
        Some(build_tls_server_config(&cfg).await?)
    };

    // ── Auth interceptor ─────────────────────────────────────────────────
    let dev_mode = cmdline_dev;
    let auth_interceptor =
        interceptor::make_auth_interceptor(cfg.allowed_client_sans.clone(), dev_mode);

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

    // ── Initialize secrets / attestation ─────────────────────────────────
    katana_secrets::tpm::SecretSealingBackend::detect().log();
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

    // ── Initialize runtime manager ──────────────────────────────────────
    let runtime_config = katana_runtime::config::DragonballConfig::load("/etc/katana/runtime.yaml")
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "runtime config load failed — using defaults");
            katana_runtime::config::DragonballConfig::default()
        });
    let workload_state_dir = data_root.join("workloads");
    let runtime_manager = Arc::new(
        katana_runtime::runtime::RuntimeManager::new(
            runtime_config,
            workload_state_dir,
            std::path::PathBuf::from("/var/log/katana/workloads"),
            Arc::clone(&storage_manager),
        )
        .await
        .map_err(|e| anyhow::anyhow!("runtime manager: {e}"))?
        .with_workload_secrets(katana_secrets::secret::WorkloadSecrets {
            manager: secret_manager.clone(),
            policies: policy_store.clone(),
        }),
    );
    runtime_manager.restore_networks(&tenant_manager).await;
    workload_drain::spawn(Arc::clone(&runtime_manager));

    // ── Start controller runtime ──────────────────────────────────────────────
    let (dep_graph, resource_store, reconcile_tx) = {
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

        // ── Register platform reconcilers ────────────────────────────────────
        // Get the store reference first so we can:
        //  1. Pre-populate MachineConfig before controllers start.
        //  2. Pass the store to platform controllers (they read config live).
        let store = ctrl_runtime.store();

        // Load current machine config and push into the store so controllers
        // have config available on their first reconcile.
        if let Some(machine_spec) = katana_common::machine_config::load_canonical_machine_config()
            .ok()
            .map(|loaded| loaded.config.machine)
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
        for c in platform.block_controllers(Arc::clone(&store)) {
            ctrl_runtime.register_boxed(c);
        }
        for c in platform.hardware_controllers(Arc::clone(&store)) {
            ctrl_runtime.register_boxed(c);
        }
        for c in platform.runtime_controllers(Arc::clone(&store)) {
            ctrl_runtime.register_boxed(c);
        }

        let graph = ctrl_runtime.dependency_graph();
        let reconcile_tx = ctrl_runtime.trigger_sender();
        tokio::spawn(ctrl_runtime.run());
        (graph, store, reconcile_tx)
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
    let pinned_gateway_maps = katana_gateway::pinned::PinnedMaps::new(
        katana_gateway::GatewayConfig::load_node().bpf_map_dir,
    );
    let gateway_rule_engine = Arc::new(katana_gateway::RuleEngine::open(
        PathBuf::from("/run/katana/gateway-rules.json"),
        pinned_gateway_maps.clone(),
    )?);
    {
        let rules = Arc::clone(&gateway_rule_engine);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                interval.tick().await;
                if katana_gateway::control::ebpf_loaded() {
                    if let Err(error) = rules.reconcile().await {
                        tracing::warn!(%error, "failed to reconcile pinned gateway rules");
                    }
                }
            }
        });
    }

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
        reconcile_tx.clone(),
    );
    let tenant_impl = services::tenant::TenantServiceImpl::new(
        Arc::clone(&tenant_manager),
        Arc::clone(&runtime_manager),
        Arc::clone(&gateway_rule_engine),
    );
    let resource_impl = services::resource::ResourceServiceImpl::new(
        Arc::clone(&resource_scheduler),
        Arc::clone(&runtime_manager),
        Arc::clone(&tenant_manager),
        Arc::clone(&storage_manager),
    )
    .with_store(Arc::clone(&resource_store))
    .with_dep_graph(dep_graph.clone());
    let storage_impl = services::storage::StorageServiceImpl::new(
        Arc::clone(&storage_manager),
        Arc::clone(&runtime_manager),
    );
    let gateway_impl = services::gateway::GatewayServiceImpl::new(
        Arc::clone(&gateway_rule_engine),
        Arc::clone(&tenant_manager),
        pinned_gateway_maps.clone(),
    );
    let attestation_impl = services::attestation::AttestationServiceImpl::new(
        Arc::clone(&attestation_verifier),
        Arc::clone(&policy_store),
        secrets_config.clone(),
    );
    let secret_impl = services::secret::SecretServiceImpl::new(
        Arc::clone(&secret_manager),
        Arc::clone(&runtime_manager),
    );

    // ── Internal Unix socket server (all services, no auth) ──────────────
    let sock_path_buf = std::env::var("KATANA_INTERNAL_SOCK")
        .unwrap_or_else(|_| "/run/katana/internal.sock".to_string());
    let sock_path = std::path::Path::new(&sock_path_buf);
    let _ = std::fs::remove_file(sock_path);
    if let Some(parent) = sock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let mut shutdown_rx1 = shutdown_rx.clone();
    let mut shutdown_rx2 = shutdown_rx.clone();

    // ── Events sink forwarder ─────────────────────────────────────────────────
    {
        let mc = katana_common::machine_config::load_canonical_machine_config_or_default()
            .map(|loaded| loaded.config)
            .unwrap_or_default();
        if let Some(sink_cfg) = mc.machine.events_sink {
            let (_, bus_rx) = event_bus.subscribe();
            events_sink::spawn(bus_rx, sink_cfg, shutdown_rx);
        }
    }

    // SIGTERM listener
    let shutdown_tx2 = shutdown_tx.clone();
    tokio::spawn(async move {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(error) => {
                tracing::warn!(%error, "failed to install SIGTERM handler");
            }
        }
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
                    reconcile_tx.clone(),
                ),
            ))
            .add_service(TenantServiceServer::new(
                services::tenant::TenantServiceImpl::new(
                    Arc::clone(&tenant_manager),
                    Arc::clone(&runtime_manager),
                    Arc::clone(&gateway_rule_engine),
                ),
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
                services::storage::StorageServiceImpl::new(
                    Arc::clone(&storage_manager),
                    Arc::clone(&runtime_manager),
                ),
            ))
            .add_service(GatewayServiceServer::new(
                services::gateway::GatewayServiceImpl::new(
                    Arc::clone(&gateway_rule_engine),
                    Arc::clone(&tenant_manager),
                    pinned_gateway_maps.clone(),
                ),
            ))
            .add_service(AttestationServiceServer::new(
                services::attestation::AttestationServiceImpl::new(
                    Arc::clone(&attestation_verifier),
                    Arc::clone(&policy_store),
                    secrets_config.clone(),
                ),
            ))
            .add_service(SecretServiceServer::new(
                services::secret::SecretServiceImpl::new(
                    Arc::clone(&secret_manager),
                    Arc::clone(&runtime_manager),
                ),
            ))
            .serve_with_incoming_shutdown(uds_stream, async move {
                shutdown_rx1.changed().await.ok();
            })
    };

    // ── External TCP server (public services, mTLS interceptor) ──────────
    let external_fut = async move {
        let builder = Server::builder()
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
            ));

        if let Some(tls_config) = tls {
            let listener = tokio::net::TcpListener::bind(external_bind_addr)
                .await
                .map_err(|e| anyhow::anyhow!("external bind {external_bind_addr}: {e}"))?;
            let incoming = tls_watch::TlsIncoming::new(listener, tls_config);
            builder
                .serve_with_incoming_shutdown(incoming, async move {
                    shutdown_rx2.changed().await.ok();
                })
                .await
                .map_err(|e| anyhow::anyhow!("external TLS server: {e}"))
        } else {
            builder
                .serve_with_shutdown(external_bind_addr, async move {
                    shutdown_rx2.changed().await.ok();
                })
                .await
                .map_err(|e| anyhow::anyhow!("external server: {e}"))
        }
    };

    // Run all three servers concurrently.
    tokio::try_join!(
        async {
            internal_fut
                .await
                .map_err(|e| anyhow::anyhow!("internal server: {e}"))
        },
        external_fut,
        async {
            maintenance_handle
                .await
                .map_err(|e| anyhow::anyhow!("maintenance task join: {e}"))?
        },
    )?;

    // Signal events sink to drain and stop.
    let _ = shutdown_tx.send(true);

    info!("katana-api stopped");
    Ok(())
}

async fn spawn_maintenance_server(
    data_root: PathBuf,
    mut shutdown_rx: watch::Receiver<bool>,
) -> anyhow::Result<JoinHandle<anyhow::Result<()>>> {
    // ── Maintenance gRPC endpoints ─────────────────────────────────────────
    // Analogous to Talos's machined maintenance API.  Exposes two RPCs:
    //   GetCACert   → public CA cert for out-of-band fingerprint verification
    //   ApplyConfig → write machineconfig.yaml (maintenance mode only)
    // :50001 presents the temporary maintenance identity without requiring a
    // client cert. :50000 exposes only CA discovery; mutation RPCs there are
    // rejected so configuration and certificate issuance always use TLS.
    let pki_dir = std::env::var("KATANA_PKI_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| data_root.join("pki"));
    let ca_path = pki_dir.join("ca.crt");
    let ca_key_path = pki_dir.join("ca.key");
    let config_path = PathBuf::from(katana_common::machine_config::MACHINE_CONFIG_PATH);
    let discovery_impl = maintenance::MaintenanceServiceImpl::new(
        ca_path.clone(),
        ca_key_path.clone(),
        config_path.clone(),
        data_root.clone(),
        false,
    );
    let tls_impl = maintenance::MaintenanceServiceImpl::new(
        ca_path,
        ca_key_path,
        config_path,
        data_root,
        true,
    );
    let discovery_addr: std::net::SocketAddr = "[::]:50000"
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid maintenance discovery address: {e}"))?;
    let listener = tokio::net::TcpListener::bind(discovery_addr)
        .await
        .map_err(|e| anyhow::anyhow!("maintenance bind {discovery_addr}: {e}"))?;
    let incoming = TcpListenerStream::new(listener);
    let tls_addr: std::net::SocketAddr = "[::]:50001"
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid maintenance TLS address: {e}"))?;
    let tls_listener = tokio::net::TcpListener::bind(tls_addr)
        .await
        .map_err(|e| anyhow::anyhow!("maintenance TLS bind {tls_addr}: {e}"))?;
    let tls_config = tls_watch::build_reloadable_server_config(tls_watch::TlsIncomingConfig {
        cert_path: pki_dir.join("server.crt"),
        key_path: pki_dir.join("server.key"),
        client_ca_path: None,
        require_client_auth: false,
        reload_marker_path: Some(PathBuf::from("/run/katana/tls-reload")),
    })
    .await?;
    let tls_incoming = tls_watch::TlsIncoming::new(tls_listener, tls_config);

    info!(
        addr = "[::]:50000",
        "maintenance CA discovery endpoint starting"
    );
    info!(
        addr = "[::]:50001",
        "maintenance temporary TLS endpoint starting"
    );

    Ok(tokio::spawn(async move {
        let mut discovery_shutdown = shutdown_rx.clone();
        let discovery = Server::builder()
            .add_service(MaintenanceServiceServer::new(discovery_impl))
            .serve_with_incoming_shutdown(incoming, async move {
                discovery_shutdown.changed().await.ok();
            });
        let secure = Server::builder()
            .add_service(MaintenanceServiceServer::new(tls_impl))
            .serve_with_incoming_shutdown(tls_incoming, async move {
                shutdown_rx.changed().await.ok();
            });
        tokio::try_join!(discovery, secure)
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("maintenance server: {e}"))
    }))
}

/// Load TLS certificates and build a hot-reloadable rustls server config.
async fn build_tls_server_config(
    cfg: &config::ApiConfig,
) -> anyhow::Result<Arc<tls_watch::ReloadingServerConfig>> {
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

    if !ca_path.exists() {
        return Err(anyhow::anyhow!(
            "client CA not found ({}) — mTLS client verification is required outside dev mode",
            ca_path.display()
        ));
    }

    tls_watch::build_reloadable_server_config(tls_watch::TlsIncomingConfig {
        cert_path: cert_path.clone(),
        key_path: key_path.clone(),
        client_ca_path: Some(ca_path.clone()),
        require_client_auth: true,
        reload_marker_path: Some(PathBuf::from("/run/katana/tls-reload")),
    })
    .await
}

fn wildcard_bind_addr(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V4(v4) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), v4.port()),
        SocketAddr::V6(v6) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), v6.port()),
    }
}
