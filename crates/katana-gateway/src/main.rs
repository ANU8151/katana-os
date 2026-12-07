use std::{path::Path, sync::Arc};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use katana_gateway::config::GatewayConfig;
use katana_gateway::control::{LoadedMarker, RUNTIME_DIR, SOCKET, STATUS_PATH, SYNC_INTERFACES};
use katana_gateway::loader::EbpfLoader;
use katana_gateway::maps::GatewayMaps;
use katana_gateway::proxy;
use katana_gateway::router::TenantRouter;
use katana_gateway::tls;

type DataPlane = Arc<Mutex<(EbpfLoader, Arc<GatewayMaps>)>>;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Install ring as the default TLS crypto provider.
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

    info!("katana-gateway starting");

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let run_dir = Path::new(RUNTIME_DIR);
    LoadedMarker::clear(run_dir)?;

    // ── Load config ──────────────────────────────────────────────────
    let cfg = GatewayConfig::load_node();

    info!(
        iface = %cfg.uplink_interface,
        proxy = %cfg.proxy_listen_addr,
        "configuration loaded"
    );

    let (plane, maps) = match EbpfLoader::load(&cfg) {
        Ok((mut loader, maps)) => {
            loader.reconcile_interfaces(&maps).await?;
            let maps = Arc::new(maps);
            let plane = Arc::new(Mutex::new((loader, maps.clone())));
            info!("eBPF programs loaded and attached");
            (Some(plane), Some(maps))
        }
        Err(error) => {
            warn!(%error, "eBPF not available — running in userspace-only mode");
            (None, None)
        }
    };

    publish_gateway_status(maps.is_some())?;
    spawn_control_socket(plane.clone()).await?;
    let loaded_marker = if maps.is_some() {
        Some(LoadedMarker::publish(run_dir, &cfg)?)
    } else {
        None
    };
    if let Some(plane) = plane {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                interval.tick().await;
                reconcile_interfaces(&plane).await;
            }
        });
    }

    // ── Build TLS config ─────────────────────────────────────────────
    let tls_cfg =
        match tls::build_server_config(&cfg.tls_cert_path, &cfg.tls_key_path, &cfg.ca_cert_path) {
            Ok(c) => Some(c),
            Err(e) => {
                warn!(error = %e, "TLS config not available — proxy disabled");
                None
            }
        };

    // ── Create router ────────────────────────────────────────────────
    let router = Arc::new(TenantRouter::new());

    // ── Spawn background tasks ───────────────────────────────────────

    // Connection tracking cleanup (every 60 seconds).
    if let Some(ref maps) = maps {
        let maps_ct = maps.clone();
        let timeout = cfg.conn_track_timeout_secs;
        tokio::spawn(async move {
            conn_track_cleanup(maps_ct, timeout).await;
        });
    }

    // Stats collector (log every 60 seconds).
    if let Some(ref maps) = maps {
        let maps_stats = maps.clone();
        tokio::spawn(async move {
            stats_collector(maps_stats).await;
        });
    }

    // ── Start L7 proxy ───────────────────────────────────────────────
    if let Some(tls_cfg) = tls_cfg {
        let cfg_proxy = cfg.clone();
        let router_proxy = router.clone();
        tokio::spawn(async move {
            if let Err(e) = proxy::run_proxy(&cfg_proxy, router_proxy, tls_cfg).await {
                error!(error = %e, "L7 proxy failed");
            }
        });
    }

    tokio::select! {
        _ = sigterm.recv() => {},
        _ = sigint.recv() => {},
    }
    drop(loaded_marker);

    // eBPF programs are detached when EbpfLoader is dropped.
    // Proxy listener is dropped when the task is cancelled.

    info!("katana-gateway stopped");
    Ok(())
}

fn publish_gateway_status(ebpf_loaded: bool) -> anyhow::Result<()> {
    std::fs::create_dir_all(RUNTIME_DIR)?;
    let status = serde_json::json!({
        "ready": true,
        "ebpf_loaded": ebpf_loaded,
        "mode": if ebpf_loaded { "ebpf" } else { "userspace-degraded" },
    });
    let tmp = format!("{STATUS_PATH}.{}.tmp", std::process::id());
    std::fs::write(&tmp, serde_json::to_vec(&status)?)?;
    std::fs::rename(tmp, STATUS_PATH)?;
    Ok(())
}

async fn spawn_control_socket(plane: Option<DataPlane>) -> anyhow::Result<()> {
    let _ = tokio::fs::remove_file(SOCKET).await;
    let listener = tokio::net::UnixListener::bind(SOCKET)?;
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let plane = plane.clone();
            tokio::spawn(async move {
                let request =
                    tokio::time::timeout(std::time::Duration::from_secs(1), stream.read_u8()).await;
                if matches!(request, Ok(Ok(SYNC_INTERFACES))) {
                    let ok = match plane {
                        Some(plane) => reconcile_interfaces(&plane).await,
                        None => true,
                    };
                    let _ = stream.write_u8(u8::from(!ok)).await;
                }
            });
        }
    });
    Ok(())
}

async fn reconcile_interfaces(plane: &DataPlane) -> bool {
    let mut guard = plane.lock().await;
    let (loader, maps) = &mut *guard;
    match loader.reconcile_interfaces(maps).await {
        Ok(()) => true,
        Err(error) => {
            warn!(%error, "failed to reconcile BPF tenant interfaces");
            false
        }
    }
}

/// Periodically clean up stale connection tracking entries.
async fn conn_track_cleanup(maps: Arc<GatewayMaps>, timeout_secs: u64) {
    let timeout_ns = timeout_secs * 1_000_000_000;
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));

    loop {
        interval.tick().await;
        match maps.cleanup_stale_connections(timeout_ns).await {
            Ok(count) if count > 0 => {
                info!(removed = count, "stale conn_track entries cleaned");
            }
            Err(e) => {
                warn!(error = %e, "conn_track cleanup failed");
            }
            _ => {}
        }
    }
}

/// Periodically log gateway statistics.
async fn stats_collector(maps: Arc<GatewayMaps>) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));

    loop {
        interval.tick().await;
        match maps.get_stats().await {
            Ok(stats) => {
                info!(
                    packets_passed = stats.packets_passed,
                    packets_dropped = stats.packets_dropped,
                    bytes_passed = stats.bytes_passed,
                    "gateway stats"
                );
            }
            Err(e) => {
                warn!(error = %e, "stats collection failed");
            }
        }
    }
}
