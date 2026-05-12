#![deny(unsafe_code)]

mod controllers;
mod registry;

use std::sync::Arc;

use registry::Registry;
use tracing::info;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(true)
        .init();

    info!("katana-network: starting NetworkLink / DHCP / Connectivity controllers");

    let registry = Registry::new();
    registry.clear_network_markers();

    let link = tokio::spawn(controllers::network_link::run(Arc::clone(&registry)));
    let dhcp = tokio::spawn(controllers::dhcp::run(Arc::clone(&registry)));
    let connectivity = tokio::spawn(controllers::connectivity::run(Arc::clone(&registry)));

    wait_for_shutdown().await;
    info!("katana-network: shutdown requested");

    link.abort();
    dhcp.abort();
    connectivity.abort();

    registry.clear_network_markers();

    Ok(())
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
