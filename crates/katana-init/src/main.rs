#![allow(unsafe_code)] // Required for reaper (signal handler + pipe) and libc calls.

mod audit;
mod initrd;
mod control;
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
    // ── -1. Initrd detection (Talos-style single binary) ───────────────────
    // If /rootfs.squashfs exists we are running as /init inside the initrd.
    // run() mounts the squashfs via dm-verity and exec's us from the squashfs.
    // After switch_root the new instance starts here without the squashfs file
    // and falls through to the normal PID 1 boot sequence below.
    if std::path::Path::new("/rootfs.squashfs").exists() {
        initrd::run(); // never returns
    }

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
    //
    // On first boot, pki::bootstrap() writes /run/katana/first-boot which
    // causes automatic maintenance mode below (defers containerd/gateway until
    // the admin runs `katactl machine bootstrap` and exits maintenance mode).
    let first_boot_pki = if dev_mode {
        warn!("katana.dev=1 — skipping PKI bootstrap, services will run WITHOUT mTLS");
        false
    } else {
        match pki::bootstrap() {
            Ok(first_boot) => {
                if first_boot {
                    info!("PKI bootstrapped — first boot — auto-entering maintenance mode");
                } else {
                    info!("PKI already present — mTLS active");
                }
                first_boot
            }
            Err(e) => {
                error!(error = %e, "PKI bootstrap failed — entering emergency maintenance mode");
                let _ = std::fs::create_dir_all("/run/katana");
                let _ = std::fs::write("/run/katana/maintenance", "1");
                let _ = std::fs::write("/run/katana/pki-error", e.to_string());
                // Do not halt — allow services to start in maintenance mode so
                // the operator can connect via the internal Unix socket to diagnose.
                false
            }
        }
    };

    // ── 6. Install zombie reaper ─────────────────────────────────────────────
    let reaper_rx = reaper::install().map_err(|e| {
        error!(error = %e, "reaper install failed");
        anyhow::anyhow!("reaper: {e}")
    })?;

    // ── 7. Create service manager and launch all services ────────────────────
    // first_boot_pki: pki.rs wrote /run/katana/first-boot — ServiceManager
    // will detect this and defer non-essential services (containerd, gateway).
    let effective_maintenance = maintenance_mode || first_boot_pki;
    if effective_maintenance {
        seq.transition(sequencer::Phase::Maintenance);
        if maintenance_mode {
            warn!("katana.maintenance=1 — entering maintenance mode; only katana-api will start");
        }
        // Ensure the flag file exists (pki.rs writes it on first boot; write
        // it here for the katana.maintenance=1 cmdline path too).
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

    let mut manager = services::ServiceManager::new(reaper_rx, effective_maintenance);
    manager.add_extension_services(extension_specs);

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

    // ── 9. Redirect stdin/stdout to VGA console if available ─────────────────
    //
    // On real hardware the kernel cmdline has `console=ttyS0,115200 console=tty0`
    // so PID 1's stdin/stdout point to /dev/console (= ttyS0 serial).
    // Redirect both to /dev/tty0 so that katana-dashboard (a child process that
    // inherits these fds) renders its TUI on the monitor instead of the serial
    // console.  On headless QEMU /dev/tty0 does not exist → no redirect.
    let has_vga = if let Ok(fd) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty0")
    {
        drop(fd); // close the test handle; reopen via libc below
        let tty0 = c"/dev/tty0";
        let fd = unsafe { libc::open(tty0.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
        if fd >= 0 {
            unsafe {
                libc::dup2(fd, libc::STDIN_FILENO);
                libc::dup2(fd, libc::STDOUT_FILENO);
                libc::close(fd);
            }
            info!("VGA console detected — stdin/stdout redirected to /dev/tty0");
        }
        true
    } else {
        false
    };

    // ── Spawn katana-dashboard as a supervised child process ─────────────────
    //
    // katana-dashboard inherits stdin/stdout (which now point at /dev/tty0 when
    // VGA is present) and renders its ratatui TUI there.  If no TTY is available
    // the binary exits immediately.  PID 1 stays alive regardless.
    //
    // Before spawning: suppress kernel printk to the console so that
    // INFO/NOTICE messages (USB events, NIC probe, etc.) don't overwrite the
    // TUI on /dev/tty0.  Only KERN_ERR (level < 3) still appears.
    // /proc/sys/kernel/printk format: "current default minimum boot-time-default"
    if has_vga {
        let _ = std::fs::write("/proc/sys/kernel/printk", "3 4 1 4\n");
        info!("kernel console log level set to 3 (errors only) — TUI owns tty0");
    }

    let dashboard_child = std::sync::Arc::new(tokio::sync::Mutex::new({
        match tokio::process::Command::new("/usr/local/bin/katana-dashboard")
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::null())
            // crossterm needs TERM to know the terminal capabilities.
            .env("TERM", "linux")
            .env("COLORTERM", "truecolor")
            .spawn()
        {
            Ok(child) => {
                info!("katana-dashboard spawned (pid={})", child.id().unwrap_or(0));
                Some(child)
            }
            Err(e) => {
                warn!(error = %e, "katana-dashboard spawn failed — running headless");
                // Restore full log level so messages appear on console.
                if has_vga {
                    let _ = std::fs::write("/proc/sys/kernel/printk", "7 4 1 7\n");
                }
                None
            }
        }
    }));
    let dashboard_child_shutdown = dashboard_child.clone();

    // ── 10. Race supervision loop, dashboard shutdown signal, OS shutdown ─────
    let reboot_triggered = tokio::select! {
        result = manager.run() => {
            if let Err(e) = result {
                error!(error = %e, "service manager exited with error");
            }
            false
        }
        // Watch for the shutdown-requested file that katana-dashboard writes
        // when the user presses 'q'.
        _ = watch_dashboard_shutdown() => {
            info!("dashboard requested shutdown");
            false
        }
        result = shutdown::wait_for_signal() => {
            if let Err(e) = result {
                error!(error = %e, "shutdown signal handler failed");
            }
            false
        }
        _ = watch_reboot_after_apply() => {
            info!("apply-config reboot signal received — rebooting to apply new config");
            manager.stop_all();
            manager.sigterm_all();
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            manager.poll_children();
            manager.sigkill_all();
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            manager.poll_children();
            true
        }
        disk = watch_install_pending() => {
            info!(disk = %disk, "disk install triggered by config");
            // Stop services gracefully before writing to disk.
            manager.stop_all();
            manager.sigterm_all();
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            manager.poll_children();
            manager.sigkill_all();
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            manager.poll_children();

            // Parse extra_kernel_args from config (best-effort).
            let extra_args: Vec<String> = katana_common::machine_config::parse_machine_config(
                &std::fs::read_to_string("/etc/katana/config.yaml").unwrap_or_default(),
            )
            .ok()
            .map(|c| c.machine.install.extra_kernel_args)
            .unwrap_or_default();

            match installer::run_full_install(&disk, &extra_args) {
                Ok(()) => {
                    info!("disk install complete — rebooting");
                    true
                }
                Err(e) => {
                    error!(error = %e, "disk install failed");
                    let _ = std::fs::write("/run/katana/install-error", e.to_string());
                    false
                }
            }
        }
    };

    // If a disk install completed, reboot immediately (bypass normal shutdown).
    if reboot_triggered {
        nix::unistd::sync();
        unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_RESTART) };
        return Ok(()); // unreachable, but satisfies the compiler
    }

    // Kill the dashboard process on shutdown so crossterm can restore the
    // terminal before we start printing shutdown messages to tty0.
    {
        let mut guard = dashboard_child_shutdown.lock().await;
        if let Some(child) = guard.as_mut() {
            let _ = child.kill().await;
            // Give crossterm a moment to run its LeaveAlternateScreen cleanup.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    // Restore full kernel log level so shutdown messages are visible on console.
    let _ = std::fs::write("/proc/sys/kernel/printk", "7 4 1 7\n");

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
/// Poll `/run/katana/shutdown-requested` until it appears.
///
/// katana-dashboard writes this file when the user presses 'q', signalling
/// that PID 1 should initiate a graceful shutdown.
async fn watch_dashboard_shutdown() {
    let path = std::path::Path::new("/run/katana/shutdown-requested");
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(500));
    loop {
        interval.tick().await;
        if path.exists() {
            let _ = std::fs::remove_file(path);
            return;
        }
    }
}

/// Poll `/run/katana/reboot-after-apply` until it appears.
///
/// Written by the maintenance API's `ApplyConfig` handler after saving the
/// machine config on first boot — analogous to Talos's apply-config auto-reboot.
async fn watch_reboot_after_apply() {
    let path = std::path::Path::new("/run/katana/reboot-after-apply");
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(500));
    loop {
        interval.tick().await;
        if path.exists() {
            let _ = std::fs::remove_file(path);
            return;
        }
    }
}

/// Poll `/run/katana/install-pending` until it appears. Returns the disk path
/// written into the file by the `POST /config` handler when `install.disk` is set.
async fn watch_install_pending() -> String {
    let path = std::path::Path::new("/run/katana/install-pending");
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        interval.tick().await;
        if let Ok(disk) = std::fs::read_to_string(path) {
            let disk = disk.trim().to_string();
            if !disk.is_empty() {
                let _ = std::fs::remove_file(path);
                return disk;
            }
        }
    }
}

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
