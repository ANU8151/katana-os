use tokio::signal::unix::{signal, SignalKind};
use tracing::info;

/// Block until SIGTERM is received.
///
/// SIGINT is Linux PID 1's Ctrl+Alt+Delete signal and is handled separately in
/// main.rs so it enters the same graceful power-off path as a physical power
/// button press.
///
/// Returns Ok(()) once a shutdown signal arrives.
pub async fn wait_for_signal() -> anyhow::Result<()> {
    let mut sigterm =
        signal(SignalKind::terminate()).map_err(|e| anyhow::anyhow!("SIGTERM handler: {e}"))?;
    sigterm.recv().await;
    info!("received SIGTERM");

    Ok(())
}
