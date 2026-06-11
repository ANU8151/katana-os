#![deny(unsafe_code)]

mod connection_tracing;
mod controllers;
mod flight_recorder;
mod registry;
mod telemetry_socket;

use std::sync::Arc;

use flight_recorder::{configured_capacity, FlightRecorder};
use registry::Registry;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(true)
        .init();

    info!("katana-network: starting NetworkLink / Declarative / DHCP / Connectivity controllers");

    let registry = Registry::new();
    registry.clear_network_markers();

    let recorder = FlightRecorder::new(configured_capacity());
    let tracing = match connection_tracing::ConnectionTracing::start(recorder.clone()) {
        Ok(tracing) => tracing,
        Err(error) => {
            info!(%error, "katana-network optional eBPF connection tracing unavailable");
            None
        }
    };

    let link = tokio::spawn(controllers::network_link::run(Arc::clone(&registry)));
    let declarative = tokio::spawn(controllers::declarative::run(Arc::clone(&registry)));
    let dhcp = tokio::spawn(controllers::dhcp::run(Arc::clone(&registry)));
    let connectivity = tokio::spawn(controllers::connectivity::run(Arc::clone(&registry)));
    let telemetry = tokio::spawn(telemetry_socket::run(recorder));

    wait_for_shutdown().await;
    info!("katana-network: shutdown requested");

    link.abort();
    declarative.abort();
    dhcp.abort();
    connectivity.abort();
    telemetry.abort();
    drop(tracing);

    registry.clear_network_markers();

    Ok(())
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(error) => {
                warn!(%error, "katana-network: failed to install SIGTERM handler");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
