// Crate-wide default: forbid unsafe. Modules that must use libc /
// signal-handling tighten this with a module-level `#![allow(unsafe_code)]`
// at the top of the file (currently: audit, initrd, main, reaper, watchdog).
// Adding `unsafe` to any other module fails to compile — preventing accidental
// unsafe creep.
#![deny(unsafe_code)]
// main.rs itself uses unsafe for reboot(2). It is isolated to a few blocks
// commented at the call site.
#![allow(unsafe_code)]

mod audit;
mod control;
mod controllers;
mod dns_cache;
mod event_log;
mod health;
mod initrd;
mod key_manager;
mod kmsg;
mod log_rotate;
mod mounts;
mod oom;
mod pki;
mod reaper;
mod registry;
mod resources;
mod runfs;
mod sequencer;
mod services;
mod shutdown;
mod watchdog;

use std::sync::Arc;

use serde::Deserialize;
use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

use registry::Registry;

const KVM_RECOVERY_WINDOW_SECS: u64 = 10;
const KVM_RECOVERY_INTERVAL_MS: u64 = 500;
const STATE_SETTLE_TIMEOUT_SECS: u64 = 7;
const STATE_SETTLE_INTERVAL_MS: u64 = 150;
const MACHINE_CONTROL_SOCKET: &str = "/run/katana/init.sock";
const MAX_BOOT_ATTEMPTS: u32 = 3;

/// Minimal staged-upgrade record (matches katana-api's StagedUpgrade struct).
#[derive(Debug, Deserialize)]
struct StagedUpgradeRecord {
    image: String,
    preserve: bool,
}

#[derive(Debug, Deserialize)]
struct NetworkRuntimeState {
    address: NetworkAddressState,
}

#[derive(Debug, Deserialize)]
struct NetworkAddressState {
    assigned: bool,
    ip: Option<String>,
    gateway: Option<String>,
}

async fn execute_staged_upgrade(record: &StagedUpgradeRecord) -> anyhow::Result<()> {
    let loaded = katana_common::machine_config::load_canonical_machine_config()?;
    let config = loaded.config;
    let install = config
        .machine
        .install
        .clone()
        .ok_or_else(|| anyhow::anyhow!("machine.install is required for upgrade"))?;
    let public_key = install.image_public_key.ok_or_else(|| {
        anyhow::anyhow!("machine.install.image_public_key is required for upgrade")
    })?;
    let (payload_dir, manifest) = katana_installer::pull_and_verify_installer(
        &record.image,
        &public_key,
        install.image_cosign_public_key.as_deref(),
    )
    .await?;
    katana_common::installer_artifact::verify_manifest_matches_machine_config(
        &manifest,
        &config,
        Some(&record.image),
    )?;
    let slot_manifest = katana_installer::write_verified_slot_payload(
        &payload_dir,
        "b",
        "/dev/disk/by-partlabel/KATANA-ROOT-B",
        "/dev/disk/by-partlabel/KATANA-VERITY-B",
        &public_key,
    )?;
    persist_meta_artifact_metadata(&slot_manifest, Some(&record.image));
    let bl = katana_bootloader::detect()
        .map_err(|e| anyhow::anyhow!("bootloader detection failed during staged upgrade: {e}"))?;
    bl.set_next_slot(katana_bootloader::Slot::B)
        .await
        .map_err(|e| {
            anyhow::anyhow!("bootloader set_next_slot failed during staged upgrade: {e}")
        })?;
    info!(
        image = %record.image,
        preserve = record.preserve,
        "staged upgrade applied — will boot from slot B"
    );
    Ok(())
}

/// Write a message directly to /dev/kmsg, bypassing the tracing framework.
///
/// Used for the very earliest boot stages where the tracing subscriber may
/// not have flushed its buffer yet, or where the printk level has been
/// suppressed by katana-loader's installer prompt.  Writes unconditionally
/// at KERN_NOTICE priority (<5>) which is always visible in production.
fn kmsg(msg: &str) {
    use std::io::Write as _;
    let line = format!("<5>katana-machine: {msg}\n");
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/dev/kmsg") {
        let _ = f.write_all(line.as_bytes());
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/dev/ttyS0") {
        let _ = f.write_all(line.as_bytes());
    }
}

async fn wait_for_state_partition_settle() -> anyhow::Result<Option<std::path::PathBuf>> {
    let handle = tokio::task::spawn_blocking(|| {
        mounts::wait_for_state_device(
            std::time::Duration::from_secs(STATE_SETTLE_TIMEOUT_SECS),
            std::time::Duration::from_millis(STATE_SETTLE_INTERVAL_MS),
        )
    });

    handle
        .await
        .map_err(|error| anyhow::anyhow!("STATE storage probe thread failed: {error}"))?
        .map_err(Into::into)
}

fn generate_bootstrap_token() -> anyhow::Result<String> {
    const ALPHANUM: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut random = [0u8; 32];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut random)?;
    let token: String = random
        .iter()
        .map(|b| ALPHANUM[(*b as usize) % ALPHANUM.len()] as char)
        .collect();
    Ok(token)
}

fn create_bootstrap_token() -> anyhow::Result<String> {
    let token = generate_bootstrap_token()?;
    runfs::write_secure("bootstrap-token", &token);
    kmsg(&format!("Bootstrap Token: {token}"));
    info!("bootstrap token generated for maintenance certificate issuance");
    Ok(token)
}

fn node_configured_from_state(state: &std::path::Path) -> bool {
    use katana_common::machine_config::{provisioning::MachineConfig, ConfigError};

    let path = state.join("machine.yaml");
    match std::fs::read(&path) {
        Ok(data) => {
            let validation = serde_yaml::from_slice::<MachineConfig>(&data)
                .map_err(ConfigError::from)
                .and_then(|config| config.validate_schema());
            match validation {
                Ok(()) => {
                    info!(
                        "provisioned MachineConfig found at {} on STATE",
                        path.display()
                    );
                    return true;
                }
                Err(error) => warn!(
                    "validate provisioned MachineConfig {}: {error}",
                    path.display()
                ),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warn!("read provisioned MachineConfig {}: {error}", path.display()),
    }
    let marker = state.join("node-configured");
    if marker.is_file() {
        info!(
            "node-configured marker found at {} on STATE",
            marker.display()
        );
        return true;
    }
    false
}

fn spawn_katana_network() -> anyhow::Result<tokio::process::Child> {
    let child = tokio::process::Command::new("/usr/local/bin/katana-network")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .spawn()?;
    let pid = child.id().unwrap_or(0);
    kmsg(&format!("katana-network spawned pid={pid}"));
    info!(pid, "katana-network spawned");
    Ok(child)
}

fn spawn_katana_dashboard() -> anyhow::Result<()> {
    let child = std::process::Command::new("/usr/local/bin/katana-dashboard")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .spawn()?;
    let pid = child.id();
    kmsg(&format!("katana-dashboard spawned pid={pid}"));
    info!(pid, "katana-dashboard spawned as early-boot dashboard");
    Ok(())
}

fn ensure_kvm_device() {
    let path = std::path::Path::new("/dev/kvm");
    if path.exists() {
        return;
    }

    // CONFIG_KVM is built in, but devtmpfs can race misc-device publication
    // during switch_root. Match the initrd fallback before probing KVM.
    let result = unsafe {
        libc::mknod(
            c"/dev/kvm".as_ptr(),
            libc::S_IFCHR | 0o666,
            libc::makedev(10, 232),
        )
    };
    if result == 0 || path.exists() {
        info!("created missing /dev/kvm device node");
    } else {
        warn!(
            error = %std::io::Error::last_os_error(),
            "failed to create /dev/kvm device node"
        );
    }
}

async fn write_platform_info() {
    let platform = katana_platform::detect();
    info!(platform = platform.name(), "platform detected");
    let Ok(mut info) = platform.platform_info().await else {
        warn!("platform metadata unavailable");
        return;
    };

    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_secs(KVM_RECOVERY_WINDOW_SECS);
    let mut interval =
        tokio::time::interval(std::time::Duration::from_millis(KVM_RECOVERY_INTERVAL_MS));
    let mut previous_kvm_available = None;

    loop {
        interval.tick().await;
        ensure_kvm_device();
        let kvm_probe = katana_platform::probe_kvm();
        info.kvm_available = kvm_probe.available;

        if previous_kvm_available != Some(kvm_probe.available) {
            if kvm_probe.nested_compatibility {
                info!(
                    reason = %kvm_probe.reason.as_deref().unwrap_or("nested hypervisor constraint"),
                    "KVM nested compatibility mode detected"
                );
            } else if kvm_probe.available {
                info!("KVM hardware acceleration is ACTIVE");
            } else {
                warn!(
                    reason = %kvm_probe.reason.as_deref().unwrap_or("unknown"),
                    "KVM hardware acceleration UNAVAILABLE - runtime will continue probing during early boot"
                );
            }
            previous_kvm_available = Some(kvm_probe.available);
        }

        match serde_json::to_vec(&info) {
            Ok(bytes) => {
                let _ = std::fs::create_dir_all("/run/katana");
                if let Err(e) = std::fs::write("/run/katana/platform-info.json", bytes) {
                    warn!(error = %e, "failed to write /run/katana/platform-info.json");
                }
            }
            Err(e) => warn!(error = %e, "failed to serialize platform info"),
        }

        if kvm_probe.available {
            info!(
                platform = %info.platform,
                kvm_available = info.kvm_available,
                "platform info written to /run/katana/platform-info.json"
            );
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            warn!(
                seconds = KVM_RECOVERY_WINDOW_SECS,
                "KVM remained unavailable during platform-info recovery window"
            );
            return;
        }
    }
}

fn parse_assigned_ip_marker(contents: &str) -> Option<String> {
    contents
        .lines()
        .find_map(|line| line.trim().strip_prefix("ip="))
        .map(str::trim)
        .filter(|ip| !ip.is_empty())
        .map(str::to_string)
}

fn read_assigned_ip_marker(path: &std::path::Path) -> Option<String> {
    parse_assigned_ip_marker(&std::fs::read_to_string(path).ok()?)
}

fn read_network_state(path: &std::path::Path) -> Option<(String, Option<String>)> {
    let state: NetworkRuntimeState = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    if !state.address.assigned {
        return None;
    }
    let ip = state.address.ip?.trim().to_string();
    if ip.is_empty() {
        return None;
    }
    Some((ip, state.address.gateway))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applet {
    Machine,
    Dashboard,
    Shutdown,
    Poweroff,
}

fn applet_from_argv0() -> Applet {
    let argv0 = std::env::args().next().unwrap_or_default();
    let name = std::path::Path::new(&argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("katana-machine");

    match name {
        "katana-dashboard" => Applet::Dashboard,
        "shutdown" => Applet::Shutdown,
        "poweroff" => Applet::Poweroff,
        "katana-machine" | "katana-init" | "init" => Applet::Machine,
        _ => Applet::Machine,
    }
}

/// Keep PID 1 alive after an unrecoverable top-level error.
///
/// Returning from `main` as PID 1 makes the kernel panic with "Attempted to
/// kill init", which hides the original userspace failure behind a kernel
/// backtrace. Write the actual cause through the early-console path and park
/// PID 1 so the machine remains diagnosable.
fn hold_pid1_in_fatal_state(message: &str) -> ! {
    let message = format!("FATAL: {message}; PID 1 will remain alive for diagnostics");
    kmsg(&message);
    eprintln!("katana-machine: {message}");

    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

fn main() -> anyhow::Result<()> {
    std::panic::set_hook(Box::new(|info| {
        println!("\n\n========================================");
        println!("KATANA-MACHINE FATAL RUST PANIC!");
        println!("========================================");
        println!("{info}");
        println!("Backtrace:");
        println!("{}", std::backtrace::Backtrace::force_capture());
        println!("========================================");
        use std::io::Write as _;
        let _ = std::io::stdout().flush();

        // PID 1 must stay alive so firmware-console diagnostics remain visible.
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }));

    let applet = applet_from_argv0();
    let pid1_machine = applet == Applet::Machine && nix::unistd::getpid().as_raw() == 1;
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) if pid1_machine => {
            hold_pid1_in_fatal_state(&format!("failed to create async runtime: {error}"))
        }
        Err(error) => return Err(error.into()),
    };
    let result = runtime.block_on(async {
        match applet {
            Applet::Machine => run().await,
            Applet::Dashboard => katana_dashboard::run_dashboard_standalone().await,
            // Linux convention: `shutdown` stops the machine cleanly, while
            // `poweroff` performs the same service drain and then powers off.
            Applet::Shutdown => send_machine_control_command("shutdown").await,
            Applet::Poweroff => send_machine_control_command("poweroff").await,
        }
    });

    if pid1_machine {
        match result {
            Ok(()) => hold_pid1_in_fatal_state("machine controller returned unexpectedly"),
            Err(error) => {
                hold_pid1_in_fatal_state(&format!("machine controller failed: {error:#}"))
            }
        }
    }

    result
}

async fn send_machine_control_command(command: &str) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;

    let mut stream = tokio::net::UnixStream::connect(MACHINE_CONTROL_SOCKET)
        .await
        .map_err(|e| anyhow::anyhow!("connect {MACHINE_CONTROL_SOCKET}: {e}"))?;
    stream
        .write_all(format!("{command}\n").as_bytes())
        .await
        .map_err(|e| anyhow::anyhow!("write {command} command: {e}"))?;
    Ok(())
}

async fn run() -> anyhow::Result<()> {
    // ── -1. Initrd detection (Talos-style single binary) ───────────────────
    if std::path::Path::new("/rootfs.squashfs").exists() {
        initrd::run(); // never returns
    }

    // ── 1. Verify we are PID 1 ──────────────────────────────────────────────
    let pid = nix::unistd::getpid();
    if pid.as_raw() != 1 {
        eprintln!(
            "WARNING: katana-machine running as PID {} (expected PID 1)",
            pid
        );
    }

    // ── 2. Initialize tracing with /dev/kmsg layer ──────────────────────────
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(env_filter)
        .with(kmsg::KmsgLayer::new())
        .init();

    // Reset printk console level immediately.  katana-loader suppresses it
    // to "1 4 1 7" (emergency-only) during the installer prompt so kernel log
    // spam doesn't corrupt the UI — that level persists across execv() into us.
    // All info! logs use KERN_INFO (level 6), which is below the threshold of 1
    // and would be silently dropped on both consoles until we reset it here.
    let _ = std::fs::write("/proc/sys/kernel/printk", "7 4 1 7\n");

    // Direct kmsg write at KERN_NOTICE (5) — visible even if the printk reset
    // above or the tracing subscriber has not taken full effect yet.
    kmsg("PID 1 started (katana-machine controller runtime) — printk reset to 7");
    info!(
        pid = pid.as_raw(),
        "katana-machine: PID 1 running (controller architecture)"
    );

    // ── 2a. Mount /run before creating PID-1 runtime state ─────────────────
    if let Err(e) = mounts::setup_run() {
        error!(error = %e, "failed to mount /run tmpfs");
        return Err(e.into());
    }

    // ── 2b. Tighten /run/katana permissions BEFORE any controller runs ─────
    // Runtime state and credentials under /run/katana must be 0700/0600
    // before anything else is allowed to write into them.
    runfs::init();

    // ── Boot sequencer ─────────────────────────────────────────────────────
    let seq = Arc::new(sequencer::Sequencer::new());
    seq.transition(sequencer::Phase::Initialize);

    // ── A/B rollback: persist pending-slot boot attempts in META ───────────
    if let Some(rollback_slot) = record_meta_boot_attempt().await {
        warn!(
            rollback_slot = %rollback_slot,
            "boot failure limit reached — requesting rollback slot"
        );
    }

    // ── 3. Mount essential filesystems ─────────────────────────────────────
    kmsg("step 3: mounting essential filesystems");
    if let Err(e) = mounts::setup() {
        error!(error = %e, "filesystem mount failed");
        return Err(e.into());
    }
    kmsg("step 3: mounts complete");
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let boot_root = cmdline
        .split_whitespace()
        .find_map(|token| token.strip_prefix("katana.squashfs="))
        .filter(|device| device.starts_with("/dev/"));

    // ── 4. Resolve STATE partition (/var/lib/katana) ───────────────────────
    // This is deliberately awaited before any later mount or service work.
    // The compact stage-1 initrd can reach PID 1 before asynchronous physical
    // storage enumeration has registered the final partition device node.
    kmsg("step 4: locating STATE partition");
    let state_partition = match wait_for_state_partition_settle().await {
        Ok(partition) => partition,
        Err(error) => {
            kmsg(&format!("STATE storage discovery failed: {error}"));
            error!(error = %error, "STATE storage discovery task failed");
            return Err(error);
        }
    };

    ensure_kvm_device();
    if let Err(e) = mounts::setup_kata_config_overlay() {
        warn!(error = %e, "writable Kata configuration overlay unavailable — runtime will reconcile in degraded mode");
    }

    // Show progress before STATE mount/install and the remaining boot phases.
    if let Err(e) = spawn_katana_dashboard() {
        warn!(error = %e, "failed to spawn early-boot dashboard");
    }

    // StorageController: mount the exact path returned by the awaited probe;
    // do not race a second discovery pass against late device registration.
    let mut state_mounted = state_partition
        .as_deref()
        .is_some_and(mounts::mount_state_device);
    if !state_mounted {
        if let Some(root) = boot_root {
            anyhow::bail!("disk boot from {root} requires KATANA_STATE mounted at /var/lib/katana");
        }
        seq.transition(sequencer::Phase::Install);
        let install_disk = cmdline
            .split_whitespace()
            .find_map(|t| t.strip_prefix("katana.install.disk=").map(str::to_string));
        let unattended_install = cmdline
            .split_whitespace()
            .any(|t| t == "katana.install.unattended=1");

        // KATANA_INSTALL_DISK is set by katana-loader before switch_root so
        // the interactive prompt never runs inside the tokio async runtime.
        let loader_choice = std::env::var("KATANA_INSTALL_DISK").ok();
        let chosen_dev = match loader_choice.as_deref() {
            Some("skip") | Some("") => {
                info!("installer: skipped by loader prompt");
                None
            }
            Some(disk) => {
                info!(device = disk, "installer: disk pre-selected by loader");
                katana_installer::run_unattended(disk)
            }
            None => {
                if let Some(ref disk) = install_disk {
                    katana_installer::run_unattended(disk)
                } else if unattended_install {
                    katana_installer::run_autoselect()
                } else {
                    None
                }
            }
        };

        if let Some(dev) = chosen_dev {
            std::env::set_var("KATANA_STATE_DEVICE_BOOTSTRAP", &dev);
            state_mounted = mounts::mount_state();
            if !state_mounted {
                warn!(device = %dev, "STATE mount failed after formatting — running ephemeral");
                mounts::setup_ephemeral_dirs();
            } else {
                info!(device = %dev, "STATE disk installed and mounted");
            }
        } else {
            if matches!(loader_choice.as_deref(), Some("skip") | Some("")) {
                info!("live boot selected without a STATE disk — running with ephemeral storage");
            } else {
                warn!("no usable STATE disk selected — running with ephemeral storage");
            }
            mounts::setup_ephemeral_dirs();
        }
        seq.transition(sequencer::Phase::Bootstrap);
    } else {
        info!("persistent STATE partition active");
    }

    if state_mounted {
        mounts::setup_persistent_runtime(boot_root)?;
    }
    let node_configured =
        state_mounted && node_configured_from_state(std::path::Path::new("/var/lib/katana"));

    // ── 4b. Generate machine-id (immutable-OS edition) ──────────────────────
    // /etc/machine-id is a symlink to /run/katana/machine-id (tmpfs).
    // Priority: persistent STATE copy → DMI product_uuid → fresh random UUID.
    ensure_machine_id();

    // ── 5. Create /dev/log syslog socket ────────────────────────────────────
    {
        let dev_log = std::path::Path::new("/dev/log");
        let _ = std::fs::remove_file(dev_log);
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

    // ── 5a. Apply staged machine config ────────────────────────────────────
    {
        let staged = katana_common::machine_config::STAGED_CONFIG_PATH;
        if std::path::Path::new(staged).exists() {
            let target = katana_common::machine_config::MACHINE_CONFIG_PATH;
            match std::fs::copy(staged, target) {
                Ok(_) => {
                    info!(src = staged, dst = target, "applied staged machine config");
                    let _ = std::fs::remove_file(staged);
                }
                Err(e) => warn!(error = %e, "failed to apply staged config — skipping"),
            }
        }
    }

    // ── 5a2. Execute staged upgrade ─────────────────────────────────────────
    {
        let staged_path = "/var/lib/katana/staged-upgrade.json";
        if std::path::Path::new(staged_path).exists() {
            info!("staged upgrade detected — executing before service startup");
            seq.transition(sequencer::Phase::Upgrade);
            match std::fs::read_to_string(staged_path) {
                Ok(json) => match serde_json::from_str::<StagedUpgradeRecord>(&json) {
                    Ok(record) => {
                        if let Err(e) = execute_staged_upgrade(&record).await {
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

    // ── 5b. Read kernel cmdline flags ──────────────────────────────────────
    let dev_mode = cmdline.split_whitespace().any(|t| t == "katana.dev=1");
    let maintenance_mode = cmdline
        .split_whitespace()
        .any(|t| t == "katana.maintenance=1");

    seq.transition(sequencer::Phase::Bootstrap);

    // Hardware and module discovery belongs to platform reconcilers after the
    // control plane starts; PID 1 must not synchronously probe hardware here.
    kmsg("step 5c: creating service registry; hardware discovery delegated to reconcilers");
    info!("katana-machine: network stack delegated to katana-network service");
    let registry = Registry::new();
    let (host_control_tx, mut host_control_rx) = tokio::sync::mpsc::channel(32);

    let mut katana_network_child = match spawn_katana_network() {
        Ok(child) => Some(child),
        Err(error) => {
            let message = format!(
                "ERROR: failed to spawn katana-network: {error}; ServiceReconciler will retry"
            );
            kmsg(&message);
            error!(error = %error, "failed to spawn katana-network; continuing in degraded mode");
            runfs::write_secure("network-spawn-error", error.to_string());
            None
        }
    };

    // PowerController: /dev/input/event* -> KEY_POWER -> graceful PID1 power-off.
    // Runs on a dedicated OS thread; evdev reads are blocking.
    controllers::power::spawn(host_control_tx.clone());

    // ── 5e. Bootstrap PKI immediately; network reconciles in background ──────
    //
    // PID 1 must never block boot on DHCP. katana-network owns continuous link
    // and DHCP reconciliation. If no address is ready at this instant, bootstrap
    // loopback/local maintenance PKI, start the local control plane, and let
    // ServiceReconciler refresh PKI + restart trustd/api when a real address
    // appears later.
    let first_boot_pki = if dev_mode {
        warn!("katana.dev=1 — skipping PKI bootstrap, services will run WITHOUT mTLS");
        false
    } else {
        let network_state = std::path::Path::new("/run/katana/network-state.json");
        let address_marker = std::path::Path::new("/run/katana/network/address-assigned");
        if let Some((ip, gateway)) = read_network_state(network_state)
            .or_else(|| read_assigned_ip_marker(address_marker).map(|ip| (ip, None)))
        {
            info!(
                ip = %ip,
                gateway = ?gateway,
                "initial DHCP address already assigned — PKI bootstrap will include physical SAN"
            );
        } else {
            let msg = "No initial address; bootstrapping loopback PKI while networking reconciles in the background.";
            kmsg(msg);
            info!("{msg}");
            runfs::write_secure("network-degraded", "1");
        }

        match pki::bootstrap() {
            Ok(first_boot) => {
                if first_boot && !node_configured {
                    info!("PKI bootstrapped — first boot — auto-entering maintenance mode");
                } else if first_boot {
                    info!("PKI bootstrapped on the provisioned node — mTLS active");
                } else {
                    info!("PKI already present — mTLS active");
                }
                first_boot && !node_configured
            }
            Err(e) => {
                // Never panic on PKI failure — the node must remain accessible via
                // the loopback maintenance API so the operator can diagnose and recover.
                error!(error = %e, "PKI bootstrap failed — entering maintenance mode (not halting)");
                runfs::write_secure("maintenance", "1");
                runfs::write_secure("pki-error", e.to_string());
                kmsg(&format!(
                    "ERROR: PKI bootstrap failed: {e} — entering maintenance mode"
                ));
                false
            }
        }
    };

    // Cloud metadata discovery must not gate the local API.
    tokio::spawn(write_platform_info());

    // ── 6. Install zombie reaper ────────────────────────────────────────────
    let reaper_rx = reaper::install().map_err(|e| {
        error!(error = %e, "reaper install failed");
        anyhow::anyhow!("reaper: {e}")
    })?;

    // ── 7. Create ServiceReconciler ─────────────────────────────────────────
    let effective_maintenance = !node_configured && (maintenance_mode || first_boot_pki);
    if effective_maintenance {
        if let Err(e) = create_bootstrap_token() {
            error!(error = %e, "failed to generate bootstrap token — halting in fatal state");
            seq.transition(sequencer::Phase::Fatal);
            runfs::write_secure(
                "fatal-error",
                format!("bootstrap token generation failed: {e}"),
            );
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
        }
        seq.transition(sequencer::Phase::Maintenance);
        if maintenance_mode {
            warn!("katana.maintenance=1 — entering maintenance mode");
        }
        runfs::write_secure("maintenance", "1");
    } else {
        let _ = std::fs::remove_file("/run/katana/maintenance");
        let _ = std::fs::remove_file("/run/katana/bootstrap-token");
        seq.transition(sequencer::Phase::Boot);
    }

    oom::spawn();
    audit::spawn();
    dns_cache::spawn();

    let _watchdog_stop = {
        let timeout = katana_common::machine_config::load_canonical_machine_config_or_default()
            .ok()
            .and_then(|loaded| loaded.config.machine.watchdog_timeout_secs);
        timeout.map(watchdog::spawn)
    };

    let extensions_dir = katana_common::machine_config::load_canonical_machine_config_or_default()
        .ok()
        .and_then(|loaded| loaded.config.machine.extensions_dir)
        .unwrap_or_else(|| "/etc/katana/extensions.d".to_string());

    let extension_specs = controllers::service_reconciler::load_extension_services(&extensions_dir);

    let (service_control_tx, service_control_rx) = tokio::sync::mpsc::channel(64);
    let mut reconciler = controllers::service_reconciler::ServiceReconciler::new(
        reaper_rx,
        Arc::clone(&registry),
        effective_maintenance,
        dev_mode,
        service_control_rx,
    );
    if let Some(child) = katana_network_child.take() {
        reconciler.adopt_running_child("katana-network", child);
    }
    reconciler.add_extension_services(extension_specs);

    // ── 8. Start control socket + sequencer ────────────────────────────────
    kmsg("step 8: ServiceReconciler created — starting control socket");
    control::spawn(service_control_tx, host_control_tx);
    // In maintenance mode the phase stays at Maintenance — the node is waiting
    // for an operator to push config via the maintenance API.  It only advances
    // to Install (when a typed install command arrives) or to Running (after a
    // configured reboot).  Do NOT overwrite Maintenance with Running here.
    if !effective_maintenance {
        seq.transition(sequencer::Phase::Running);
        kmsg("step 8: boot phase Running — entering main service reconcile loop");
    } else {
        kmsg("step 8: maintenance mode — phase stays Maintenance, waiting for ApplyConfig");
    }
    let (install_shutdown, install_shutdown_rx) = tokio::sync::watch::channel(false);
    let (install_reboot, install_reboot_rx) = tokio::sync::oneshot::channel();
    let install_controller = effective_maintenance.then(|| {
        let seq = Arc::clone(&seq);
        tokio::spawn(async move {
            controllers::install::run(&seq, install_shutdown_rx, install_reboot).await
        })
    });

    // ── A/B boot confirmation ──────────────────────────────────────────────
    if node_configured {
        tokio::spawn(confirm_boot_when_health_policy_satisfied());
    } else {
        info!("bootloader: live/unconfigured boot, confirmation not applicable");
    }

    // ── 9. Enter service reconciler ─────────────────────────────────────────
    kmsg("step 9: reached — entering service reconciler");

    // ── 10. Run reconciler + OS signals ────────────────────────────────────
    let reboot_triggered = tokio::select! {
        _ = async {
            if install_reboot_rx.await.is_err() {
                std::future::pending::<()>().await;
            }
        } => true,
        result = reconciler.run() => {
            if let Err(e) = result {
                error!(error = %e, "service reconciler exited with error");
            }
            false
        }
        result = shutdown::wait_for_signal() => {
            if let Err(e) = result {
                error!(error = %e, "shutdown signal handler failed");
            }
            false
        }
        result = watch_ctrl_alt_delete() => {
            if let Err(e) = result {
                error!(error = %e, "Ctrl+Alt+Delete signal handler failed");
                false
            } else {
                info!("Ctrl+Alt+Delete received — initiating graceful power-off");
                false
            }
        }
        command = host_control_rx.recv() => match command {
          None => {
            error!("PID1 host control channel closed");
            false
          }
          Some(control::HostControlCommand::Shutdown | control::HostControlCommand::Poweroff) => {
            info!("typed host power-off command received — initiating graceful shutdown");
            false
          }
          Some(control::HostControlCommand::Reboot) => {
            info!("typed host reboot command received — rebooting to apply new state");
            reconciler.stop_all();
            reconciler.sigterm_all();
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            reconciler.poll_children();
            reconciler.sigkill_all();
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            reconciler.poll_children();
            true
          }
          Some(control::HostControlCommand::Install { disk }) => {
            // Write directly to /dev/kmsg before anything else so this is
            // visible even if the serial console loglevel is suppressed.
            kmsg(&format!("INSTALL TRIGGERED: disk={disk} — stopping services and running full installer"));
            info!(disk = %disk, "disk install triggered by config — stopping services");
            seq.transition(sequencer::Phase::Install);

            // Cryptographically verify either the configured installer OCI or
            // the boot-bound offline installer carried by the live ISO.
            let mut config_yaml = std::fs::read_to_string(
                katana_common::machine_config::INSTALL_CONFIG_PATH,
            )
            .or_else(|_| {
                std::fs::read_to_string(katana_common::machine_config::MACHINE_CONFIG_PATH)
            })
                .unwrap_or_default();
            let mut parsed_config = katana_common::machine_config::parse_machine_config(&config_yaml)
                .map_err(|error| anyhow::anyhow!("parse MachineConfig for install trigger: {error}"))?;
            let install = parsed_config
                .machine
                .install
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("install trigger has no validated machine.install"))?;
            let image = install.image.clone();
            let public_key = install.image_public_key.clone();
            let cosign_public_key = install.image_cosign_public_key.clone();
            let extra_args = install.extra_kernel_args.clone();
            let (payload_dir, manifest) = if let Some(image) = image.as_deref() {
                let public_key = public_key.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("machine.install.image_public_key is required")
                })?;
                katana_installer::pull_and_verify_installer(
                    image,
                    public_key,
                    cosign_public_key.as_deref(),
                )
                .await?
            } else {
                let payload_dir = std::path::PathBuf::from(
                    "/run/katana/offline-media/installer",
                );
                let public_key = std::fs::read_to_string(
                    payload_dir.join("installer-public-key.hex"),
                )
                .map_err(|error| {
                    anyhow::anyhow!(
                        "machine.install.image is absent and no offline ISO installer is available: {error}"
                    )
                })?;
                let public_key = public_key.trim().to_string();
                let manifest = katana_common::installer_artifact::verify_payload_dir(
                    &payload_dir,
                    &public_key,
                )
                .map_err(|error| anyhow::anyhow!("offline ISO installer verification failed: {error}"))?;
                katana_common::installer_artifact::verify_manifest_matches_machine_config(
                    &manifest,
                    &parsed_config,
                    None,
                )?;
                let install = parsed_config.machine.install.as_mut().ok_or_else(|| {
                    anyhow::anyhow!("validated machine.install disappeared")
                })?;
                install.image_public_key = Some(public_key);
                install
                    .schematic_id
                    .get_or_insert_with(|| manifest.schematic_id.clone());
                config_yaml = serde_yaml::to_string(&parsed_config)
                    .map_err(|error| anyhow::anyhow!("serialize resolved offline MachineConfig: {error}"))?;
                info!(
                    schematic_id = %manifest.schematic_id,
                    version = %manifest.version,
                    "installer: signed offline ISO payload verified"
                );
                (payload_dir, manifest)
            };
            katana_common::installer_artifact::verify_manifest_matches_machine_config(
                &manifest,
                &parsed_config,
                image.as_deref(),
            )?;

            // Stop services to free RAM — but do NOT call mounts::teardown*().
            // /proc, /sys, /dev, and the active squashfs mounts must remain
            // live while the installer partitions the disk and writes the image.
            reconciler.stop_all();
            reconciler.sigterm_all();
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            reconciler.poll_children();
            reconciler.sigkill_all();
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            reconciler.poll_children();

            match katana_installer::run_full_install(&disk, &config_yaml, &extra_args, &payload_dir) {
                Ok(()) => {
                    persist_meta_artifact_metadata(&manifest, image.as_deref());
                    info!("disk install complete — syncing and rebooting");
                    do_reboot()
                }
                Err(e) => {
                    // NEVER reboot on installer failure — the error must stay
                    // visible on the console so the operator can read it.
                    // PID 1 must remain alive (kernel panic otherwise), so we
                    // loop forever yielding to tokio instead of exiting.
                    let msg = format!("INSTALLER FAILED on {disk}: {e}");
                    kmsg(&msg);
                    error!(disk = %disk, error = %e,
                           "disk install FAILED — sleeping indefinitely (NOT rebooting)");
                    runfs::write_secure("install-error", e.to_string());
                    seq.transition(sequencer::Phase::Fatal);
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                    }
                }
            }
          }
        }
    };

    if let Some(controller) = install_controller {
        let _ = install_shutdown.send(true);
        let _ = controller.await;
    }

    // ── 11. Graceful shutdown ───────────────────────────────────────────────
    seq.transition(if reboot_triggered {
        sequencer::Phase::Rebooting
    } else {
        sequencer::Phase::Shutdown
    });
    info!("initiating graceful shutdown");
    reconciler.stop_all();
    reconciler.sigterm_all();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));
    loop {
        tick.tick().await;
        reconciler.poll_children();
        if reconciler.all_stopped() {
            info!("all services stopped cleanly");
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            warn!("shutdown timeout — sending SIGKILL");
            reconciler.sigkill_all();
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            reconciler.poll_children();
            break;
        }
    }

    // ── 12. Factory reset ──────────────────────────────────────────────────
    let reset_path = "/run/katana/reset-requested";
    if !reboot_triggered && std::path::Path::new(reset_path).exists() {
        if let Ok(payload) = std::fs::read_to_string(reset_path) {
            let wipe_data = payload
                .parse::<serde_json::Value>()
                .ok()
                .and_then(|v| v.get("wipe_data").and_then(|b| b.as_bool()))
                .unwrap_or(false);
            info!(wipe_data, "factory reset: wiping node state");
            if let Err(e) = std::fs::remove_dir_all("/var/lib/katana") {
                warn!(error = %e, "factory reset: failed to remove /var/lib/katana");
            }
            if wipe_data {
                for path in &["/var/lib/containerd", "/etc/katana"] {
                    let _ = std::fs::remove_dir_all(path);
                }
            }
            info!("factory reset complete — node will start fresh on next boot");
        }
    }

    // ── 13. Unmount & sync ─────────────────────────────────────────────────
    info!("unmounting filesystems");
    mounts::teardown_state();
    mounts::teardown();
    info!("syncing disks");
    nix::unistd::sync();
    info!("Katana init shutdown complete");

    if reboot_triggered {
        do_reboot();
    }
    do_poweroff();
}

// ── Signal watchers ───────────────────────────────────────────────────────────

async fn watch_ctrl_alt_delete() -> anyhow::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut sigint =
        signal(SignalKind::interrupt()).map_err(|e| anyhow::anyhow!("SIGINT handler: {e}"))?;
    sigint.recv().await;
    Ok(())
}

/// Generate or restore `/run/katana/machine-id` so `/etc/machine-id`
/// (which is a squashfs symlink → `/run/katana/machine-id`) resolves to a
/// stable UUID without requiring a writable `/etc`.
///
/// Priority:
///   1. Persistent copy in STATE: `/var/lib/katana/machine-id`.
///   2. DMI hardware UUID from `/sys/class/dmi/id/product_uuid`.
///   3. Random UUID from `/proc/sys/kernel/random/uuid`.
///
/// The chosen value is written to `/run/katana/machine-id` (tmpfs) AND
/// persisted to `/var/lib/katana/machine-id` (STATE disk) so it survives reboots.
fn ensure_machine_id() {
    const RUN_PATH: &str = "/run/katana/machine-id";
    const STATE_PATH: &str = "/var/lib/katana/machine-id";

    // Already written this boot (e.g. double-call guard).
    if std::path::Path::new(RUN_PATH).exists() {
        return;
    }

    let uuid = if let Ok(s) = std::fs::read_to_string(STATE_PATH) {
        let s = s.trim().to_string();
        if !s.is_empty() {
            info!("machine-id: restored from STATE ({s})");
            s
        } else {
            generate_machine_id()
        }
    } else {
        generate_machine_id()
    };

    let _ = std::fs::create_dir_all("/run/katana");
    if let Err(e) = std::fs::write(RUN_PATH, format!("{uuid}\n")) {
        warn!(error = %e, "machine-id: failed to write {RUN_PATH}");
        return;
    }
    // Persist so the same ID is used after reboot.
    if let Err(e) = std::fs::write(STATE_PATH, format!("{uuid}\n")) {
        warn!(error = %e, "machine-id: failed to persist to {STATE_PATH} (ephemeral boot)");
    }
    info!("machine-id: {uuid}");
}

fn generate_machine_id() -> String {
    // Prefer DMI hardware UUID (stable across OS installs, unique per chassis).
    if let Ok(dmi) = std::fs::read_to_string("/sys/class/dmi/id/product_uuid") {
        let dmi = dmi.trim().to_lowercase();
        if !dmi.is_empty()
            && dmi != "not settable"
            && !dmi.starts_with("to be filled")
            && dmi != "00000000-0000-0000-0000-000000000000"
        {
            info!("machine-id: using DMI product_uuid");
            return dmi;
        }
    }
    // Fallback: kernel random UUID (changes every boot; acceptable for ephemeral nodes).
    let uuid = std::fs::read_to_string("/proc/sys/kernel/random/uuid")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !uuid.is_empty() {
        info!("machine-id: generated random UUID (no DMI)");
        return uuid;
    }
    // Last resort: compile-time constant (should never happen on real Linux).
    "00000000-0000-0000-0000-000000000000".into()
}

/// Flush all pending disk writes and reboot the kernel.
///
/// Primary path: `reboot(2)` syscall via libc.  If that call returns (meaning
/// it failed — EPERM or kernel not configured for reboot), falls back to the
/// sysrq-trigger interface which works regardless of capability state.
/// After both attempts, sleeps indefinitely so that PID-1 exit (which would
/// cause a kernel panic) is avoided — the sysrq path will have triggered a
/// hard reset by then.
fn do_reboot() -> ! {
    nix::unistd::sync();

    // Primary: reboot(2) syscall.  Returns only on error.
    let rc = unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_RESTART) };
    if rc < 0 {
        let errno = std::io::Error::last_os_error();
        // Write directly to kmsg so this is visible even if tracing is flushed.
        let msg = format!("<3>katana-machine: reboot(2) failed ({errno}) - trying sysrq-trigger\n");
        if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/dev/kmsg") {
            use std::io::Write as _;
            let _ = f.write_all(msg.as_bytes());
        }

        // Fallback: sysrq 'b' = immediate reboot (no sync — already done above).
        let _ = std::fs::write("/proc/sys/kernel/sysrq", b"1");
        let _ = std::fs::write("/proc/sysrq-trigger", b"b");
    }

    // If somehow we reach here, spin — do not exit PID 1 (kernel panic).
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// Flush pending writes and ask ACPI to power the machine off.
///
/// This is the common terminal path for dashboard shutdown, SIGTERM,
/// Ctrl+Alt+Del, and the physical power button.  Keeping the syscall here
/// ensures services are stopped and filesystems are torn down by PID1 before
/// power is removed.
fn do_poweroff() -> ! {
    nix::unistd::sync();

    let rc = unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF) };
    if rc < 0 {
        let errno = std::io::Error::last_os_error();
        let msg =
            format!("<3>katana-machine: poweroff(2) failed ({errno}) - trying halt fallback\n");
        if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/dev/kmsg") {
            use std::io::Write as _;
            let _ = f.write_all(msg.as_bytes());
        }
        let _ = unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_HALT) };
    }

    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

async fn record_meta_boot_attempt() -> Option<String> {
    let current_slot = current_boot_slot().await?;
    let meta = katana_common::boot_meta::BootMetaPartition::canonical();
    let mut record = match meta.read() {
        Ok(record) => record,
        Err(e) => {
            if std::path::Path::new(katana_common::boot_meta::META_PARTITION_PATH).exists() {
                warn!(error = %e, "boot META read failed; rollback tracking disabled for this boot");
            }
            return None;
        }
    };

    let rollback_slot = record.record_boot_attempt(&current_slot, MAX_BOOT_ATTEMPTS);
    if let Err(e) = meta.write(&record) {
        warn!(error = %e, "boot META write failed after boot-attempt update");
        return None;
    }

    let _ = std::fs::create_dir_all("/run/katana");
    let _ = std::fs::write(
        "/run/katana/boot-attempts",
        record.boot_attempts.to_string(),
    );

    if let Some(slot) = rollback_slot.as_deref() {
        if let Some(boot_slot) = bootloader_slot(slot) {
            match katana_bootloader::detect() {
                Ok(bl) => {
                    if let Err(e) = bl.set_next_slot(boot_slot).await {
                        warn!(error = %e, slot, "bootloader: failed to set rollback slot");
                    }
                }
                Err(e) => warn!(error = %e, slot, "bootloader: cannot request rollback slot"),
            }
        }
    }

    rollback_slot
}

fn commit_meta_boot_success(current_slot: &katana_bootloader::Slot) {
    let meta = katana_common::boot_meta::BootMetaPartition::canonical();
    let mut record = match meta.read() {
        Ok(record) => record,
        Err(e) => {
            if std::path::Path::new(katana_common::boot_meta::META_PARTITION_PATH).exists() {
                warn!(error = %e, "boot META read failed; cannot commit healthy boot metadata");
            }
            return;
        }
    };
    record.record_boot_success(&current_slot.to_string());
    if let Err(e) = meta.write(&record) {
        warn!(error = %e, "boot META write failed while committing healthy boot");
    }
}

async fn confirm_boot_when_health_policy_satisfied() {
    let policy = katana_common::machine_config::load_canonical_machine_config_or_default()
        .map(|loaded| loaded.config.machine.upgrade.health_policy)
        .unwrap_or_default();
    let min_uptime = std::time::Duration::from_secs(policy.min_uptime_secs.unwrap_or(10));
    let timeout = std::time::Duration::from_secs(policy.timeout_secs.unwrap_or(300));
    let started = std::time::Instant::now();

    if !min_uptime.is_zero() {
        tokio::time::sleep(min_uptime).await;
    }

    loop {
        if boot_health_policy_satisfied(&policy) {
            match katana_bootloader::detect() {
                Ok(bl) => {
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
                        info!(
                            slot = %current_slot,
                            require_api = policy.require_api,
                            require_runtime = policy.require_runtime,
                            require_network = policy.require_network,
                            require_workloads = policy.require_workloads,
                            "bootloader: slot confirmed after health policy"
                        );
                    }
                    commit_meta_boot_success(&current_slot);
                    let _ = std::fs::write("/run/katana/boot-attempts", "0");
                }
                Err(e) => {
                    warn!(error = %e, "bootloader not detected — skipping boot confirmation");
                }
            }
            return;
        }

        if started.elapsed() >= timeout {
            warn!(
                require_api = policy.require_api,
                require_runtime = policy.require_runtime,
                require_network = policy.require_network,
                require_workloads = policy.require_workloads,
                "boot health policy timed out; leaving boot unconfirmed so A/B attempt accounting can continue"
            );
            return;
        }
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

fn boot_health_policy_satisfied(
    policy: &katana_common::machine_config::UpgradeHealthPolicySpec,
) -> bool {
    if policy.require_network
        && !std::path::Path::new("/run/katana/network/connectivity-connected").exists()
    {
        return false;
    }

    let services: Vec<serde_json::Value> = std::fs::read("/run/katana/service-status.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    if policy.require_api && !services_running(&services, &["katana-api", "katana-trustd"]) {
        return false;
    }
    if policy.require_runtime && !services_running(&services, &["containerd"]) {
        return false;
    }
    if policy.require_workloads
        && !std::path::Path::new("/run/katana/workload-reconcile-ok").exists()
    {
        return false;
    }
    true
}

fn services_running(services: &[serde_json::Value], names: &[&str]) -> bool {
    names.iter().all(|name| {
        services.iter().any(|service| {
            service.get("name").and_then(|value| value.as_str()) == Some(*name)
                && service
                    .get("state")
                    .and_then(|value| value.as_str())
                    .is_some_and(|state| state == "running")
        })
    })
}

fn persist_meta_artifact_metadata(
    manifest: &katana_common::installer_artifact::InstallerManifest,
    installer_image: Option<&str>,
) {
    let meta = katana_common::boot_meta::BootMetaPartition::canonical();
    let mut record = meta.read().unwrap_or_default();
    record.schematic_id = Some(manifest.schematic_id.clone());
    record.installed_version = Some(manifest.version.clone());
    record.architecture = Some(manifest.architecture.clone());
    record.platform = Some(manifest.platform.clone());
    record.installer_image = installer_image
        .map(str::to_string)
        .or(record.installer_image);
    record.rootfs_sha256 = Some(manifest.rootfs.sha256.clone());
    record.verity_root_hash = Some(manifest.verity_params.root_hash.clone());
    record.sequence = record.sequence.saturating_add(1);
    if let Err(error) = meta.write(&record) {
        warn!(error = %error, "boot META write failed while persisting artifact metadata");
    }
}

async fn current_boot_slot() -> Option<String> {
    if let Some(slot) = current_boot_slot_from_cmdline() {
        return Some(slot);
    }

    match katana_bootloader::detect() {
        Ok(bl) => bl.get_active_slot().await.ok().map(|slot| slot.to_string()),
        Err(_) => None,
    }
}

fn current_boot_slot_from_cmdline() -> Option<String> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").ok()?;
    cmdline
        .split_whitespace()
        .find_map(|arg| arg.strip_prefix("katana.slot="))
        .and_then(katana_common::boot_meta::normalize_slot)
}

fn bootloader_slot(slot: &str) -> Option<katana_bootloader::Slot> {
    match katana_common::boot_meta::normalize_slot(slot)?.as_str() {
        "a" => Some(katana_bootloader::Slot::A),
        "b" => Some(katana_bootloader::Slot::B),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::parse_assigned_ip_marker;

    #[test]
    fn parses_assigned_ip_from_network_marker() {
        let marker = "iface=eth0\nip=192.168.100.6\ngateway=192.168.100.1\ndns=1.1.1.1\n";
        assert_eq!(
            parse_assigned_ip_marker(marker).as_deref(),
            Some("192.168.100.6")
        );
    }

    #[test]
    fn ignores_non_ip_marker_changes() {
        let old = "iface=eth0\nip=192.168.100.6\ngateway=192.168.100.1\ndns=1.1.1.1\n";
        let rewritten = "iface=eth0\nip=192.168.100.6\ngateway=192.168.100.254\ndns=8.8.8.8\n";
        assert_eq!(
            parse_assigned_ip_marker(old),
            parse_assigned_ip_marker(rewritten)
        );
    }
}
