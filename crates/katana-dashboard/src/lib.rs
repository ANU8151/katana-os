#![allow(unsafe_code)]

mod boot_info;
mod connections;
mod dashboard;
mod insights;
mod kmsg_reader;
mod metrics;
mod service_status;
mod system_info;

use std::ffi::CString;

use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

const MACHINE_CONTROL_SOCKET: &str = "/run/katana/init.sock";

pub async fn run_dashboard_standalone() -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    run_dashboard().await
}

pub async fn run_dashboard() -> anyhow::Result<()> {
    ensure_terminal_env();

    // PID 1 is headless. The dashboard owns VGA setup and redirects its own
    // stdin/stdout to /dev/tty1 (or /dev/tty0 fallback) before starting ratatui.
    if !bind_vga_console() {
        info!("VGA TTY not available - dashboard exiting (headless mode)");
        return Ok(());
    }

    // Suppress kernel printk on the VGA console so log spam does not corrupt the
    // TUI. Serial still receives logs through /dev/kmsg.
    let _ = std::fs::write("/proc/sys/kernel/printk", "3 4 1 4\n");

    info!("katana-dashboard starting");

    // katana-machine writes /run/katana/service-status.json on the first state
    // change. Wait up to 8 s so the initial panel shows real data, not empty.
    let status_path = std::path::Path::new("/run/katana/service-status.json");
    for _ in 0..16 {
        if status_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    if !status_path.exists() {
        warn!("service-status.json not yet available - starting with empty service list");
    }

    let sys_info = system_info::SystemInfo::new();

    let (kmsg_tx, kmsg_rx) = tokio::sync::mpsc::channel(512);
    kmsg_reader::spawn(kmsg_tx);

    let conn_rx = connections::spawn();
    let metrics_rx = metrics::spawn();

    let result = match dashboard::run(sys_info, kmsg_rx, conn_rx, metrics_rx).await {
        Ok(true) => {
            info!("user requested shutdown via dashboard");
            request_machine_command("shutdown").await?;
            Ok(())
        }
        Ok(false) => {
            info!("dashboard loop exited normally");
            Ok(())
        }
        Err(e) => {
            error!(error = %e, "dashboard exited with error");
            Err(e)
        }
    };

    let _ = std::fs::write("/proc/sys/kernel/printk", "7 4 1 7\n");
    result
}

async fn request_machine_command(command: &str) -> anyhow::Result<()> {
    let mut stream = UnixStream::connect(MACHINE_CONTROL_SOCKET)
        .await
        .map_err(|e| anyhow::anyhow!("connect machine control socket: {e}"))?;
    stream
        .write_all(format!("{command}\n").as_bytes())
        .await
        .map_err(|e| anyhow::anyhow!("write machine control command: {e}"))?;
    Ok(())
}

fn ensure_terminal_env() {
    if std::env::var("TERM").is_err() {
        // SAFETY: called at dashboard process startup before this crate spawns
        // worker tasks.
        unsafe { libc::setenv(c"TERM".as_ptr(), c"linux".as_ptr(), 1) };
    }
    if std::env::var("COLORTERM").is_err() {
        // SAFETY: called at dashboard process startup before this crate spawns
        // worker tasks.
        unsafe { libc::setenv(c"COLORTERM".as_ptr(), c"truecolor".as_ptr(), 1) };
    }
}

fn bind_vga_console() -> bool {
    let Some(tty_path) = ["/dev/tty1", "/dev/tty0"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
    else {
        return false;
    };

    let tty_c = match CString::new(tty_path) {
        Ok(value) => value,
        Err(_) => return false,
    };
    // SAFETY: `tty_c` is a valid NUL-terminated path. The returned fd is checked
    // before use and closed after dup2.
    let fd = unsafe { libc::open(tty_c.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    if fd < 0 {
        warn!(tty = tty_path, "failed to open VGA TTY");
        return false;
    }

    // SAFETY: `fd` is open, and dup2 atomically replaces stdin/stdout for this
    // process only. PID 1 remains untouched.
    let stdin_ok = unsafe { libc::dup2(fd, libc::STDIN_FILENO) } >= 0;
    let stdout_ok = unsafe { libc::dup2(fd, libc::STDOUT_FILENO) } >= 0;
    // SAFETY: `fd` is no longer needed after dup2 attempts.
    unsafe { libc::close(fd) };

    if !(stdin_ok && stdout_ok) {
        warn!(tty = tty_path, "failed to bind VGA TTY");
        return false;
    }

    // SAFETY: stdout has just been redirected; isatty only inspects the fd.
    let is_tty = unsafe { libc::isatty(libc::STDOUT_FILENO) } == 1;
    if is_tty {
        info!(tty = tty_path, "VGA console bound");
    }
    is_tty
}
