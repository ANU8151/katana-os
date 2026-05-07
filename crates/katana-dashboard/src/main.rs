mod connections;
mod dashboard;
mod kmsg_reader;
mod service_status;
mod system_info;

use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // ── Logging ──────────────────────────────────────────────────────────────
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    // ── Ensure TERM is set ───────────────────────────────────────────────────
    // katana-init sets TERM=linux, but guard against running standalone.
    if std::env::var("TERM").is_err() {
        // SAFETY: single-threaded at this point, before tokio spawns workers.
        unsafe { libc::setenv(c"TERM".as_ptr(), c"linux".as_ptr(), 1) };
    }

    // ── TTY detection ────────────────────────────────────────────────────────
    // katana-init redirects its stdin/stdout to /dev/tty0 before spawning us,
    // so our inherited stdout IS the VGA console.  If stdout is not a TTY
    // (headless QEMU, piped output) exit cleanly — no TUI possible.
    let is_tty = unsafe { libc::isatty(libc::STDOUT_FILENO) } == 1;
    if !is_tty {
        info!("stdout is not a TTY — dashboard exiting (headless mode)");
        return Ok(());
    }

    info!("katana-dashboard starting");

    // ── Wait for service status file ─────────────────────────────────────────
    // katana-init writes /run/katana/service-status.json on the first state
    // change.  Wait up to 8 s so the initial panel shows real data, not empty.
    let status_path = std::path::Path::new("/run/katana/service-status.json");
    for _ in 0..16 {
        if status_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    if !status_path.exists() {
        warn!("service-status.json not yet available — starting with empty service list");
    }

    // ── Start /proc background reader ────────────────────────────────────────
    let sys_info = system_info::SystemInfo::new();

    // ── Start /dev/kmsg reader ───────────────────────────────────────────────
    // Channel depth of 512 absorbs a burst of boot-time messages without
    // blocking the OS thread; the TUI drains it on every frame (every 2 s).
    let (kmsg_tx, kmsg_rx) = tokio::sync::mpsc::channel(512);
    kmsg_reader::spawn(kmsg_tx);

    // ── Start TrafficMonitorController ───────────────────────────────────────
    // Background tokio task; polls /proc/net/{tcp,tcp6,udp,udp6} every 2 s
    // and publishes parsed connection state via a watch channel.
    let conn_rx = connections::spawn();

    // ── Run TUI loop ─────────────────────────────────────────────────────────
    match dashboard::run(sys_info, kmsg_rx, conn_rx).await {
        Ok(true) => {
            info!("user requested shutdown via dashboard");
            let _ = std::fs::write("/run/katana/shutdown-requested", "dashboard");
        }
        Ok(false) => {
            info!("dashboard loop exited normally");
        }
        Err(e) => {
            error!(error = %e, "dashboard exited with error");
            return Err(e);
        }
    }

    Ok(())
}
