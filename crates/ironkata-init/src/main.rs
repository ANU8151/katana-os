#![allow(unsafe_code)] // Required for reaper (signal handler + pipe) and libc calls.

mod dashboard;
mod kmsg;
mod mounts;
mod reaper;
mod services;
mod shutdown;
mod tui;

use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // ── 1. Verify we are PID 1 ──────────────────────────────────────────────
    let pid = nix::unistd::getpid();
    if pid.as_raw() != 1 {
        eprintln!(
            "WARNING: ironkata-init running as PID {} (expected PID 1)",
            pid
        );
    }

    // ── 2. Initialize tracing with /dev/kmsg layer ──────────────────────────
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::registry()
        .with(env_filter)
        .with(kmsg::KmsgLayer::new())
        .init();

    info!(pid = pid.as_raw(), "IronKata init starting");

    // ── 3. Mount essential filesystems ───────────────────────────────────────
    if let Err(e) = mounts::setup() {
        error!(error = %e, "filesystem mount failed");
        return Err(e.into());
    }

    // ── 4. Install zombie reaper ─────────────────────────────────────────────
    let reaper_rx = reaper::install().map_err(|e| {
        error!(error = %e, "reaper install failed");
        anyhow::anyhow!("reaper: {e}")
    })?;

    // ── 5. Create service manager and launch all services ────────────────────
    let mut manager = services::ServiceManager::new(reaper_rx);
    let events_rx = manager.subscribe();
    let service_snapshot = manager.snapshot();

    // ── 6. Start system info collector ───────────────────────────────────────
    let sys_info = dashboard::system_info::SystemInfo::new();

    // ── 7. Race supervision loop, dashboard, and shutdown signal ─────────────
    tokio::select! {
        result = manager.run() => {
            if let Err(e) = result {
                error!(error = %e, "service manager exited with error");
            }
        }
        result = dashboard::run(events_rx, sys_info, service_snapshot) => {
            match result {
                Ok(true) => info!("dashboard: user requested shutdown"),
                Ok(false) => info!("dashboard: event channel closed"),
                Err(e) => error!(error = %e, "dashboard exited with error"),
            }
        }
        result = shutdown::wait_for_signal() => {
            if let Err(e) = result {
                error!(error = %e, "shutdown signal handler failed");
            }
        }
    }

    // ── 8. Graceful shutdown sequence ────────────────────────────────────────
    info!("initiating graceful shutdown");
    manager.stop_all();
    manager.sigterm_all();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));

    loop {
        tick.tick().await;
        manager.poll_children();

        if manager.all_stopped() {
            info!("all services stopped cleanly");
            break;
        }

        if tokio::time::Instant::now() >= deadline {
            warn!("shutdown timeout — sending SIGKILL to remaining services");
            manager.sigkill_all();
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            manager.poll_children();
            break;
        }
    }

    // ── 9. Unmount & sync ────────────────────────────────────────────────────
    info!("unmounting filesystems");
    mounts::teardown();

    info!("syncing disks");
    nix::unistd::sync();

    info!("IronKata init shutdown complete");
    Ok(())
}
