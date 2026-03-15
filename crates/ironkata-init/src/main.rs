#![allow(unsafe_code)] // Required for reaper (signal handler + pipe) and libc calls.

mod dashboard;
mod kmsg;
mod mounts;
mod pki;
mod reaper;
mod sequencer;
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
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::registry()
        .with(env_filter)
        .with(kmsg::KmsgLayer::new())
        .init();

    info!(pid = pid.as_raw(), "IronKata init starting");

    // ── Boot sequencer ────────────────────────────────────────────────────────
    let seq = sequencer::Sequencer::new();
    seq.transition(sequencer::Phase::Initialize);

    // ── 3. Mount essential filesystems ───────────────────────────────────────
    if let Err(e) = mounts::setup() {
        error!(error = %e, "filesystem mount failed");
        return Err(e.into());
    }

    // ── 4. Mount STATE partition (/var/lib/ironkata) ─────────────────────────
    if mounts::mount_state() {
        info!("persistent STATE partition active");
    } else {
        warn!("running with ephemeral storage — data will not survive reboot");
    }

    // ── 5. Create /dev/log syslog socket ────────────────────────────────────
    // containerd-shim-kata-v2 (Go binary) requires a Unix syslog socket or it
    // refuses to start.  We create a minimal UDP+stream listener that discards
    // all messages — no syslogd daemon required.
    {
        let dev_log = std::path::Path::new("/dev/log");
        let _ = std::fs::remove_file(dev_log); // remove stale socket if any
        match tokio::net::UnixDatagram::bind(dev_log) {
            Ok(sock) => {
                info!("syslog socket created at /dev/log");
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    loop {
                        if sock.recv(&mut buf).await.is_err() {
                            break;
                        }
                    }
                });
            }
            Err(e) => warn!(error = %e, "failed to create /dev/log syslog socket"),
        }
    }

    // ── 5b. Bootstrap PKI (first boot only) ─────────────────────────────────
    // Skip PKI bootstrap when `ironkata.dev=1` is present in the kernel cmdline.
    // This allows the API to start in plaintext dev mode for testing.
    let dev_mode = std::fs::read_to_string("/proc/cmdline")
        .map(|c| c.split_whitespace().any(|t| t == "ironkata.dev=1"))
        .unwrap_or(false);

    seq.transition(sequencer::Phase::Bootstrap);

    if dev_mode {
        warn!("ironkata.dev=1 — skipping PKI bootstrap, services will run WITHOUT mTLS");
    } else {
        match pki::bootstrap() {
            Ok(true) => info!("PKI bootstrapped — mTLS enabled for all services"),
            Ok(false) => info!("PKI already present — mTLS active"),
            Err(e) => warn!(error = %e, "PKI bootstrap failed — services will run in dev mode"),
        }
    }

    // ── 5c. Bring up network interface ───────────────────────────────────────
    // Find the first non-loopback Ethernet interface and request a DHCP lease.
    // This enables the gRPC API port to be reachable (e.g. via QEMU SLIRP).
    setup_network();

    // ── 6. Install zombie reaper ─────────────────────────────────────────────
    let reaper_rx = reaper::install().map_err(|e| {
        error!(error = %e, "reaper install failed");
        anyhow::anyhow!("reaper: {e}")
    })?;

    // ── 7. Create service manager and launch all services ────────────────────
    seq.transition(sequencer::Phase::Boot);
    let mut manager = services::ServiceManager::new(reaper_rx);
    let events_rx = manager.subscribe();
    let service_snapshot = manager.snapshot();

    // ── 8. Start system info collector ───────────────────────────────────────
    seq.transition(sequencer::Phase::Running);
    let sys_info = dashboard::system_info::SystemInfo::new();

    // ── 9. Race supervision loop, dashboard, and shutdown signal ─────────────
    //
    // Show TUI on any terminal EXCEPT serial consoles (ttyS*, ttyUSB*, ttyAMA*).
    // Serial consoles are used with -nographic QEMU or physical serial lines where
    // crossterm raw mode would corrupt the output stream.
    // Real hardware (VGA), QEMU -display gtk, and dev terminals all get the TUI.
    let is_interactive_tty = {
        let is_tty = unsafe { libc::isatty(libc::STDOUT_FILENO) } == 1;
        if is_tty {
            let dev_path = std::fs::read_link("/proc/self/fd/1")
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let is_serial = dev_path.contains("ttyS")
                || dev_path.contains("ttyUSB")
                || dev_path.contains("ttyAMA");
            !is_serial
        } else {
            false
        }
    };

    if is_interactive_tty {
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
    } else {
        info!("no interactive TTY detected — running headless (TUI disabled)");
        tokio::select! {
            result = manager.run() => {
                if let Err(e) = result {
                    error!(error = %e, "service manager exited with error");
                }
            }
            result = shutdown::wait_for_signal() => {
                if let Err(e) = result {
                    error!(error = %e, "shutdown signal handler failed");
                }
            }
        }
    }

    // ── 10. Graceful shutdown sequence ───────────────────────────────────────
    seq.transition(sequencer::Phase::Shutdown);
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

    // ── 11. Unmount & sync ───────────────────────────────────────────────────
    info!("unmounting filesystems");
    mounts::teardown_state();
    mounts::teardown();

    info!("syncing disks");
    nix::unistd::sync();

    info!("IronKata init shutdown complete");
    Ok(())
}

/// Bring up the first non-loopback network interface using DHCP.
///
/// Reads `/sys/class/net/` to discover Ethernet interfaces, calls
/// `ip link set <iface> up`, then spawns `busybox udhcpc -n -q` for
/// one-shot DHCP.  Both `ip` and `udhcpc` are expected to live in `/bin/`
/// (busybox multi-call binary).  Failures are logged as warnings — missing
/// network does not abort boot.
fn setup_network() {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        warn!("could not read /sys/class/net — skipping network setup");
        return;
    };

    for entry in entries.flatten() {
        let iface = entry.file_name().to_string_lossy().into_owned();
        if iface == "lo" {
            continue;
        }
        // Only handle real Ethernet or virtual (virtio) NICs.
        // Skip wlan, tunX, etc. — they need separate configuration.
        let dev_type_path = entry.path().join("type");
        if let Ok(dev_type) = std::fs::read_to_string(&dev_type_path) {
            // ARPHRD_ETHER = 1
            if dev_type.trim() != "1" {
                continue;
            }
        }

        // Bring the interface up.
        let up_status = std::process::Command::new("/bin/ip")
            .args(["link", "set", &iface, "up"])
            .status();
        match up_status {
            Ok(s) if s.success() => info!(iface = %iface, "network interface up"),
            Ok(s) => warn!(iface = %iface, code = %s, "ip link set up returned non-zero"),
            Err(e) => warn!(iface = %iface, error = %e, "ip link set up failed"),
        }

        // Run DHCP (-n = fail if no lease, -q = quit after lease, -i = iface).
        match std::process::Command::new("/bin/busybox")
            .args(["udhcpc", "-n", "-q", "-i", &iface])
            .status()
        {
            Ok(s) if s.success() => info!(iface = %iface, "DHCP lease obtained"),
            Ok(s) => warn!(iface = %iface, code = %s, "udhcpc returned non-zero"),
            Err(e) => warn!(iface = %iface, error = %e, "udhcpc failed"),
        }

        break; // Only configure the first suitable interface.
    }
}
