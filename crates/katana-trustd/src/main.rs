#![deny(unsafe_code)]

mod service;

use std::path::Path;

use anyhow::Context;
use tonic::transport::Server;
use tracing::info;

use katana_proto::trustd::trustd_service_server::TrustdServiceServer;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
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

    info!("katana-trustd starting");
    katana_crypto::tpm::SecretSealingBackend::detect().log();

    let pki_dir = std::env::var("KATANA_PKI_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/var/lib/katana/pki"));

    let sock_path_str = std::env::var("KATANA_TRUSTD_SOCK")
        .unwrap_or_else(|_| "/run/katana/trustd.sock".to_string());
    let sock_path = Path::new(&sock_path_str);

    // Remove stale socket
    let _ = std::fs::remove_file(sock_path);
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let trustd_service = service::TrustdServiceImpl::load(&pki_dir)
        .await
        .context("failed to load PKI from disk")?;
    trustd_service.spawn_disk_reload_watcher();

    let uds =
        tokio::net::UnixListener::bind(sock_path).context("failed to bind trustd Unix socket")?;
    let uds_stream = tokio_stream::wrappers::UnixListenerStream::new(uds);

    info!(sock = %sock_path.display(), "trustd listening");

    // SIGTERM handler
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(error) => {
                tracing::warn!(%error, "failed to install SIGTERM handler");
            }
        }
        let _ = shutdown_tx.send(true);
    });

    Server::builder()
        .add_service(TrustdServiceServer::new(trustd_service))
        .serve_with_incoming_shutdown(uds_stream, async move {
            shutdown_rx.changed().await.ok();
        })
        .await
        .context("trustd server error")?;

    info!("katana-trustd stopped");
    Ok(())
}
