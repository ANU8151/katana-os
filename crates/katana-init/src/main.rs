#![allow(unsafe_code)] // Required for reaper (signal handler + pipe) and libc calls.

mod audit;
mod control;
mod dashboard;
mod dns_cache;
mod event_log;
mod health;
mod installer;
mod key_manager;
mod kmsg;
mod log_rotate;
mod mounts;
mod oom;
mod pki;
mod reaper;
mod sequencer;
mod services;
mod shutdown;
mod tui;
mod watchdog;

use serde::Deserialize;
use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

/// Minimal staged-upgrade record (matches katana-api's StagedUpgrade struct).
#[derive(Debug, Deserialize)]
struct StagedUpgradeRecord {
    image: String,
    preserve: bool,
}

fn execute_staged_upgrade(record: &StagedUpgradeRecord) -> anyhow::Result<()> {
    // Use the bootloader crate to set next-boot slot, then copy the image.
    let slot = katana_bootloader::Slot::B;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let bl = katana_bootloader::detect();
        if let Err(e) = bl.set_next_slot(slot).await {
            warn!(error = %e, "bootloader set_next_slot failed during staged upgrade");
        }
    });
    // Copy image to B slot directory.
    let slot_dir = std::path::Path::new("/boot/katana-b");
    std::fs::create_dir_all(slot_dir)?;
    std::fs::copy(&record.image, slot_dir.join("katana.squashfs"))?;
    info!(
        image = %record.image,
        preserve = record.preserve,
        "staged upgrade applied — will boot from slot B"
    );
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // ── 0. Install ring as the default rustls crypto provider ─────────────
    // katana-crypto pulls in rustls with both ring + aws-lc-rs enabled.
    // Without this, any TLS operation panics with "no crypto provider".
    // Also prevents aws-lc-rs assembly from executing unsupported CPU
    // instructions (AVX/AES-NI) on older bare-metal hardware → segfault.
    let _ = rustls::crypto::ring::default_provider().install_default();

    // ── 1. Verify we are PID 1 ──────────────────────────────────────────────
    let pid = nix::unistd::getpid();
    if pid.as_raw() != 1 {
        eprintln!(
            "WARNING: katana-init running as PID {} (expected PID 1)",
            pid
        );
    }

    // ── 2. Initialize tracing with /dev/kmsg layer ──────────────────────────
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::registry()
        .with(env_filter)
        .with(kmsg::KmsgLayer::new())
        .init();

    info!(pid = pid.as_raw(), "Katana init starting");

    // ── Boot sequencer ────────────────────────────────────────────────────────
    let seq = std::sync::Arc::new(sequencer::Sequencer::new());
    seq.transition(sequencer::Phase::Initialize);

    // ── A/B rollback: check boot failure counter ──────────────────────────────
    // Before mounting STATE, track consecutive boot failures via a tmpfs counter.
    // If the last boot didn't reach Running state (marker absent), we count it
    // as a failure. After 3 failures we request a slot swap.
    let boot_failures = check_and_increment_boot_failures();
    if boot_failures >= 3 {
        warn!(
            boot_failures,
            "boot failure limit reached — requesting slot swap"
        );
        let bl = katana_bootloader::detect();
        if let Err(e) = bl.set_next_slot(katana_bootloader::Slot::B).await {
            warn!(error = %e, "bootloader: failed to set next slot");
        }
    }

    // ── 3. Mount essential filesystems ───────────────────────────────────────
    if let Err(e) = mounts::setup() {
        error!(error = %e, "filesystem mount failed");
        return Err(e.into());
    }

    // ── 4. Mount STATE partition (/var/lib/katana) ─────────────────────────
    // If no labeled STATE disk is found on first boot, run the installer.
    // Installer mode is controlled by kernel cmdline:
    //   katana.install.disk=<dev>   → unattended (specific disk, no prompts)
    //   katana.install.unattended=1 → auto-select first disk with 10s countdown
    //   (neither)                     → interactive menu
    if !mounts::mount_state() {
        seq.transition(sequencer::Phase::Install);
        let early_cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
        let install_disk = early_cmdline
            .split_whitespace()
            .find_map(|t| t.strip_prefix("katana.install.disk=").map(str::to_string));
        let unattended_install = early_cmdline
            .split_whitespace()
            .any(|t| t == "katana.install.unattended=1");

        let chosen_dev = if let Some(ref disk) = install_disk {
            installer::run_unattended(disk)
        } else if unattended_install {
            installer::run_autoselect()
        } else {
            installer::run()
        };

        if let Some(dev) = chosen_dev {
            // Retry mount after formatting.
            if !mounts::mount_state() {
                warn!(device = %dev, "STATE mount failed after formatting — running ephemeral");
            } else {
                info!(device = %dev, "STATE disk installed and mounted");
            }
        } else {
            warn!("no STATE disk selected — running with ephemeral storage");
        }
        seq.transition(sequencer::Phase::Bootstrap);
    } else {
        info!("persistent STATE partition active");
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

    // ── 5a. Apply staged machine config ─────────────────────────────────────
    // Written by `katana machine config --staged`. Applied before PKI so that
    // hostname and other early-boot settings take effect on this boot.
    {
        let staged = "/run/katana/staged-config.yaml";
        if std::path::Path::new(staged).exists() {
            let target = "/etc/katana/config.yaml";
            match std::fs::copy(staged, target) {
                Ok(_) => {
                    info!(src = staged, dst = target, "applied staged machine config");
                    let _ = std::fs::remove_file(staged);
                }
                Err(e) => warn!(error = %e, "failed to apply staged config — skipping"),
            }
        }
    }

    // ── 5a2. Execute staged upgrade ──────────────────────────────────────────
    // Written by `katana machine upgrade --stage`. Executed here so the OS image
    // is fresh before any services start.
    {
        let staged_path = "/var/lib/katana/staged-upgrade.json";
        if std::path::Path::new(staged_path).exists() {
            info!("staged upgrade detected — executing before service startup");
            seq.transition(sequencer::Phase::Upgrade);
            match std::fs::read_to_string(staged_path) {
                Ok(json) => match serde_json::from_str::<StagedUpgradeRecord>(&json) {
                    Ok(record) => {
                        if let Err(e) = execute_staged_upgrade(&record) {
                            warn!(error = %e, "staged upgrade failed — continuing boot");
                        }
                        let _ = std::fs::remove_file(staged_path);
                    }
                    Err(e) => {
                        warn!(error = %e, "invalid staged upgrade record — skipping");
                        let _ = std::fs::remove_file(staged_path);
                    }
                },
                Err(e) => warn!(error = %e, "failed to read staged upgrade record"),
            }
            seq.transition(sequencer::Phase::Bootstrap);
        }
    }

    // ── 5b. Read kernel cmdline flags ─────────────────────────────────────────
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let dev_mode = cmdline.split_whitespace().any(|t| t == "katana.dev=1");
    let maintenance_mode = cmdline
        .split_whitespace()
        .any(|t| t == "katana.maintenance=1");

    seq.transition(sequencer::Phase::Bootstrap);

    // ── 5c. Load PCI hardware modules (NIC, storage) ─────────────────────────
    // Scan /sys/bus/pci/devices/*/modalias and call modprobe for each alias.
    // This is deterministic and does not require a hotplug daemon (udevd/mdev).
    // Runs before platform network so NIC interfaces appear before DHCP.
    if let Ok(pci_devs) = std::fs::read_dir("/sys/bus/pci/devices") {
        for dev_entry in pci_devs.flatten() {
            let modalias_path = dev_entry.path().join("modalias");
            if let Ok(alias) = std::fs::read_to_string(&modalias_path) {
                let alias = alias.trim();
                if !alias.is_empty() {
                    let _ = std::process::Command::new("modprobe").arg(alias).output();
                }
            }
        }
        info!("PCI modalias scan complete — NIC/storage modules loaded");
    }
    // KVM is CPU-based (no PCI modalias) — load explicitly for kata containers.
    for kmod in &["kvm", "kvm_intel", "kvm_amd"] {
        let _ = std::process::Command::new("modprobe").arg(kmod).output();
    }

    // ── 5d. Detect platform and configure network ─────────────────────────────
    // IMPORTANT: DHCP runs BEFORE PKI bootstrap so that the server cert SAN
    // includes the real node IP assigned by DHCP (e.g. 192.168.1.10). Without
    // this, remote `katactl` clients fail TLS verification when connecting by IP.
    {
        let platform = katana_platform::detect();
        info!(platform = platform.name(), "platform detected");
        if let Err(e) = platform.configure_network().await {
            warn!(error = %e, "platform network setup failed");
        }
        if let Ok(info) = platform.platform_info().await {
            match serde_json::to_vec(&info) {
                Ok(bytes) => {
                    let _ = std::fs::create_dir_all("/run/katana");
                    let _ = std::fs::write("/run/katana/platform-info.json", bytes);
                    info!(platform = %info.platform, "platform info written to /run/katana/platform-info.json");
                }
                Err(e) => warn!(error = %e, "failed to serialize platform info"),
            }
        }
    }

    // ── 5e. Bootstrap PKI (first boot only) ─────────────────────────────────
    // Runs AFTER DHCP so the real node IP is included in the server cert SAN.
    // Skip PKI bootstrap when `katana.dev=1` is present in the kernel cmdline.
    // This allows the API to start in plaintext dev mode for testing.
    if dev_mode {
        warn!("katana.dev=1 — skipping PKI bootstrap, services will run WITHOUT mTLS");
    } else {
        match pki::bootstrap() {
            Ok(true) => info!("PKI bootstrapped — mTLS enabled for all services"),
            Ok(false) => info!("PKI already present — mTLS active"),
            Err(e) => warn!(error = %e, "PKI bootstrap failed — services will run in dev mode"),
        }
    }

    // ── 6. Install zombie reaper ─────────────────────────────────────────────
    let reaper_rx = reaper::install().map_err(|e| {
        error!(error = %e, "reaper install failed");
        anyhow::anyhow!("reaper: {e}")
    })?;

    // ── 7. Create service manager and launch all services ────────────────────
    if maintenance_mode {
        seq.transition(sequencer::Phase::Maintenance);
        warn!("katana.maintenance=1 — entering maintenance mode; only katana-api will start");
        // Write flag file so katana-api can read it and block non-Machine services.
        let _ = std::fs::create_dir_all("/run/katana");
        let _ = std::fs::write("/run/katana/maintenance", "1");
    } else {
        seq.transition(sequencer::Phase::Boot);
    }
    // ── OOM controller (PSI-based cgroup kill) ────────────────────────────────
    oom::spawn();

    // ── Audit log consumer ────────────────────────────────────────────────────
    audit::spawn();

    // ── DNS caching forwarder ─────────────────────────────────────────────────
    dns_cache::spawn();

    // ── Hardware watchdog timer ───────────────────────────────────────────────
    // Read timeout from MachineConfig if present.
    let _watchdog_stop = {
        let timeout = katana_common::machine_config::parse_machine_config(
            &std::fs::read_to_string("/etc/katana/config.yaml").unwrap_or_default(),
        )
        .ok()
        .and_then(|c| c.machine.watchdog_timeout_secs);
        timeout.map(watchdog::spawn)
    };

    // ── K: Extension services hot-reload ─────────────────────────────────────
    // Scan extensions_dir (default /etc/katana/extensions.d/) for YAML specs
    // and spawn them after the core services. Loaded before the supervision loop.
    let extensions_dir = katana_common::machine_config::parse_machine_config(
        &std::fs::read_to_string("/etc/katana/config.yaml").unwrap_or_default(),
    )
    .ok()
    .and_then(|c| c.machine.extensions_dir)
    .unwrap_or_else(|| "/etc/katana/extensions.d".to_string());
    let extension_specs = services::load_extension_services(&extensions_dir);

    let mut manager = services::ServiceManager::new(reaper_rx, maintenance_mode);
    manager.add_extension_services(extension_specs);
    let events_rx = manager.subscribe();
    let service_snapshot = manager.snapshot();

    // ── 8. Start system info collector + control socket ──────────────────────
    control::spawn();
    seq.transition(sequencer::Phase::Running);

    // ── A/B boot confirmation ─────────────────────────────────────────────────
    // Reached Running phase — confirm this boot as good.
    // 1. Write EFI variable (or file marker on non-EFI).
    // 2. Commit slot in the bootloader (clears pending-rollback flag).
    // 3. Reset the consecutive failure counter.
    {
        let bl = katana_bootloader::detect();
        let current_slot = bl
            .get_active_slot()
            .await
            .unwrap_or(katana_bootloader::Slot::A);
        if let Err(e) = katana_bootloader::confirm_boot(current_slot) {
            warn!(error = %e, "boot confirmation write failed");
        }
        if let Err(e) = bl.commit_slot(current_slot).await {
            warn!(error = %e, "bootloader: failed to mark slot good");
        } else {
            info!(slot = %current_slot, "bootloader: slot confirmed and committed");
        }
        // Reset the boot failure counter now that we've successfully reached Running.
        let _ = std::fs::write("/run/katana/boot-attempts", "0");
    }

    let sys_info = dashboard::system_info::SystemInfo::new();

    // ── 9. Race supervision loop, dashboard, and shutdown signal ─────────────
    //
    // TUI detection — Talos-style: prefer /dev/tty0 (VGA) over /dev/console.
    //
    // On real hardware the kernel cmdline has `console=ttyS0,115200 console=tty0`
    // so /dev/console = tty0 (VGA) and the TUI shows on the monitor.  On headless
    // QEMU (-nographic) /dev/console = ttyS0 and /dev/tty0 does not exist →
    // headless mode.  On a developer terminal /proc/self/fd/1 resolves to a pts
    // device → TUI enabled.
    //
    // Priority:
    //   1. /dev/tty0 exists and is writable  → VGA display present → show TUI
    //   2. stdout is a non-serial TTY         → dev terminal        → show TUI
    //   3. otherwise                          → headless            → no TUI
    let is_interactive_tty = if std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty0")
        .is_ok()
    {
        // PID 1's stdin/stdout point to /dev/console (= ttyS0 with our cmdline).
        // Redirect both to /dev/tty0 so crossterm reads keyboard from VGA and
        // renders to the VGA display instead of the serial console.
        let tty0 = c"/dev/tty0";
        let fd = unsafe { libc::open(tty0.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
        if fd >= 0 {
            unsafe {
                libc::dup2(fd, libc::STDIN_FILENO);
                libc::dup2(fd, libc::STDOUT_FILENO);
                libc::close(fd);
            }
            info!("VGA console detected — stdin/stdout redirected to /dev/tty0, TUI enabled");
        } else {
            info!("VGA console detected (/dev/tty0) — TUI enabled");
        }
        true
    } else {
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
        // Dashboard runs in a separate task so that if it crashes or exits
        // (crossterm error, user closes terminal, etc.) the service manager
        // and shutdown handler keep running.  Only a user 'q' press or an
        // explicit shutdown signal should bring down PID 1.
        let dashboard_task = tokio::spawn(async move {
            match dashboard::run(events_rx, sys_info, service_snapshot).await {
                Ok(true) => {
                    info!("dashboard: user requested shutdown");
                    true
                }
                Ok(false) => {
                    info!("dashboard: event channel closed — continuing headless");
                    false
                }
                Err(e) => {
                    error!(error = %e, "dashboard exited with error — continuing headless");
                    false
                }
            }
        });

        tokio::select! {
            result = manager.run() => {
                if let Err(e) = result {
                    error!(error = %e, "service manager exited with error");
                }
            }
            // Only exit if dashboard explicitly returned true (user pressed 'q').
            Ok(true) = dashboard_task => {
                info!("dashboard requested shutdown");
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

    // ── 11. Factory reset (if requested) ─────────────────────────────────────
    let reset_path = "/run/katana/reset-requested";
    if std::path::Path::new(reset_path).exists() {
        if let Ok(payload) = std::fs::read_to_string(reset_path) {
            let wipe_data = payload
                .parse::<serde_json::Value>()
                .ok()
                .and_then(|v| v.get("wipe_data").and_then(|b| b.as_bool()))
                .unwrap_or(false);
            info!(wipe_data, "factory reset: wiping node state");

            // Always wipe STATE-related directories in /var/lib/katana.
            if let Err(e) = std::fs::remove_dir_all("/var/lib/katana") {
                warn!(error = %e, "factory reset: failed to remove /var/lib/katana");
            }
            if wipe_data {
                // Additional data volumes — best-effort removal.
                for path in &["/var/lib/containerd", "/etc/katana"] {
                    let _ = std::fs::remove_dir_all(path);
                }
            }
            info!("factory reset complete — node will start fresh on next boot");
        }
    }

    // ── 12. Unmount & sync ───────────────────────────────────────────────────
    info!("unmounting filesystems");
    mounts::teardown_state();
    mounts::teardown();

    info!("syncing disks");
    nix::unistd::sync();

    info!("Katana init shutdown complete");
    Ok(())
}

/// Track consecutive boot failures for A/B rollback.
///
/// Reads the current failure count from `/run/katana/boot-attempts`, increments
/// it (or starts at 1 if absent), writes it back, and returns the new count.
///
/// The counter is reset to 0 in `main()` after a successful `Running` transition.
/// Because `/run` is on tmpfs it resets on every power cycle, but that is correct:
/// we only want to count *consecutive* failures within a session.
fn check_and_increment_boot_failures() -> u32 {
    let path = "/run/katana/boot-attempts";
    let current: u32 = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let next = current + 1;
    let _ = std::fs::create_dir_all("/run/katana");
    let _ = std::fs::write(path, next.to_string());
    next
}
