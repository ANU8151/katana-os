use tokio::signal::unix::{signal, SignalKind};
use tracing::info;

/// Block until SIGTERM or SIGINT is received.
///
/// Returns Ok(()) once a shutdown signal arrives.
pub async fn wait_for_signal() -> anyhow::Result<()> {
    let mut sigterm =
        signal(SignalKind::terminate()).map_err(|e| anyhow::anyhow!("SIGTERM handler: {e}"))?;
    let mut sigint =
        signal(SignalKind::interrupt()).map_err(|e| anyhow::anyhow!("SIGINT handler: {e}"))?;

    tokio::select! {
        _ = sigterm.recv() => info!("received SIGTERM"),
        _ = sigint.recv() => info!("received SIGINT"),
    }

    Ok(())
}
