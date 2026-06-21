use std::sync::Arc;

use tracing::{error, info, warn};

use katana_gateway::config::GatewayConfig;
use katana_gateway::loader::EbpfLoader;
use katana_gateway::maps::GatewayMaps;
use katana_gateway::proxy;
use katana_gateway::router::TenantRouter;
use katana_gateway::rules::RuleEngine;
use katana_gateway::tls;

const GATEWAY_READY_SOCKET: &str = "/run/katana/gateway.sock";
const GATEWAY_STATUS_PATH: &str = "/run/katana/gateway-status.json";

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

    // ── Load config ──────────────────────────────────────────────────
    let cfg = GatewayConfig::load("/etc/katana/gateway.yaml").unwrap_or_else(|_| {
        info!("using default gateway configuration");
        GatewayConfig::default()
    });

    info!(
        iface = %cfg.uplink_interface,
        proxy = %cfg.proxy_listen_addr,
        "configuration loaded"
    );

    // ── Load eBPF programs ───────────────────────────────────────────
    // _ebpf_loader must stay alive for the entire process lifetime —
    // dropping it detaches all XDP/TC programs from the interface.
    let (_ebpf_loader, maps, _rule_engine) = match EbpfLoader::load(&cfg) {
        Ok((loader, maps)) => {
            let maps = Arc::new(maps);
            let engine = Arc::new(RuleEngine::with_maps(maps.clone()));
            info!("eBPF programs loaded and attached");
            (Some(loader), Some(maps), engine)
        }
        Err(e) => {
            warn!(error = %e, "eBPF not available — running in userspace-only mode");
            let engine = Arc::new(RuleEngine::standalone());
            (None, None, engine)
        }
    };

    publish_gateway_status(maps.is_some())?;
    spawn_readiness_socket().await?;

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

    // ── Await SIGTERM for graceful shutdown ───────────────────────────
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut sigterm) => {
            sigterm.recv().await;
        }
        Err(error) => {
            warn!(%error, "failed to install SIGTERM handler");
        }
    }

    info!("received SIGTERM, shutting down");

    // eBPF programs are detached when EbpfLoader is dropped.
    // Proxy listener is dropped when the task is cancelled.

    info!("katana-gateway stopped");
    Ok(())
}

fn publish_gateway_status(ebpf_loaded: bool) -> anyhow::Result<()> {
    std::fs::create_dir_all("/run/katana")?;
    let status = serde_json::json!({
        "ready": true,
        "ebpf_loaded": ebpf_loaded,
        "mode": if ebpf_loaded { "ebpf" } else { "userspace-degraded" },
    });
    let tmp = format!("{GATEWAY_STATUS_PATH}.{}.tmp", std::process::id());
    std::fs::write(&tmp, serde_json::to_vec(&status)?)?;
    std::fs::rename(tmp, GATEWAY_STATUS_PATH)?;
    Ok(())
}

async fn spawn_readiness_socket() -> anyhow::Result<()> {
    let _ = tokio::fs::remove_file(GATEWAY_READY_SOCKET).await;
    let listener = tokio::net::UnixListener::bind(GATEWAY_READY_SOCKET)?;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    Ok(())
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
