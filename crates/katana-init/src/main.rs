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
mod runfs;
mod sequencer;
mod services;
mod shutdown;
mod watchdog;

use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

use registry::Registry;

const MODPROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Maximum seconds to wait for a DHCP address before unblocking boot.
/// After this timeout the system continues with loopback-only maintenance API
/// and no network-dependent PKI SAN — it never hard-blocks forever.
const PKI_NETWORK_TIMEOUT_SECS: u64 = 45;

/// Minimal staged-upgrade record (matches katana-api's StagedUpgrade struct).
#[derive(Debug, Deserialize)]
struct StagedUpgradeRecord {
    image: String,
    preserve: bool,
}

fn execute_staged_upgrade(record: &StagedUpgradeRecord) -> anyhow::Result<()> {
    let slot = katana_bootloader::Slot::B;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let bl = katana_bootloader::detect().map_err(|e| {
            anyhow::anyhow!("bootloader detection failed during staged upgrade: {e}")
        })?;
        bl.set_next_slot(slot).await.map_err(|e| {
            anyhow::anyhow!("bootloader set_next_slot failed during staged upgrade: {e}")
        })
    })?;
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

/// Write a message directly to /dev/kmsg, bypassing the tracing framework.
///
/// Used for the very earliest boot stages where the tracing subscriber may
/// not have flushed its buffer yet, or where the printk level has been
/// suppressed by katana-loader's installer prompt.  Writes unconditionally
/// at KERN_NOTICE priority (<5>) which is always visible in production.
fn kmsg(msg: &str) {
    use std::io::Write as _;
    let line = format!("<5>katana-init: {msg}\n");
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/dev/kmsg") {
        let _ = f.write_all(line.as_bytes());
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/dev/ttyS0") {
        let _ = f.write_all(line.as_bytes());
    }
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

#[derive(Debug)]
enum ModprobeRunError {
    Timeout,
    Exec(std::io::Error),
}

impl std::fmt::Display for ModprobeRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "timed out after {}s", MODPROBE_TIMEOUT.as_secs()),
            Self::Exec(e) => write!(f, "execution failed: {e}"),
        }
    }
}

async fn run_modprobe(args: &[&str]) -> Result<Output, ModprobeRunError> {
    let output = tokio::process::Command::new("modprobe")
        .args(args)
        .kill_on_drop(true)
        .output();

    match tokio::time::timeout(MODPROBE_TIMEOUT, output).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err(ModprobeRunError::Exec(e)),
        Err(_) => Err(ModprobeRunError::Timeout),
    }
}

async fn resolve_modalias(alias: &str) -> String {
    let output = run_modprobe(&["--resolve-alias", alias]).await;

    match output {
        Ok(output) if output.status.success() => {
            let modules = String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(",");
            if modules.is_empty() {
                "<none>".to_string()
            } else {
                modules
            }
        }
        _ => "<unresolved>".to_string(),
    }
}

async fn modprobe_pci_modalias(alias: &str, pci_device: &str, pci_path: &std::path::Path) {
    let modules = resolve_modalias(alias).await;
    let pci_path = pci_path.display().to_string();

    kmsg(&format!(
        "step 5c: about to modprobe pci_device={pci_device} modules={modules} alias={alias}"
    ));
    info!(
        pci_device = %pci_device,
        pci_path = %pci_path,
        modalias = %alias,
        modules = %modules,
        "about to load PCI module(s) via modalias"
    );

    match run_modprobe(&[alias]).await {
        Ok(output) if output.status.success() => {
            kmsg(&format!(
                "step 5c: modprobe complete pci_device={pci_device} modules={modules} alias={alias}"
            ));
            info!(
                pci_device = %pci_device,
                pci_path = %pci_path,
                modalias = %alias,
                modules = %modules,
                "PCI module(s) loaded via modalias"
            );
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            kmsg(&format!(
                "step 5c: modprobe failed pci_device={pci_device} modules={modules} status={}",
                output.status
            ));
            warn!(
                pci_device = %pci_device,
                pci_path = %pci_path,
                modalias = %alias,
                modules = %modules,
                status = %output.status,
                stderr = %stderr.trim(),
                "PCI modalias modprobe failed"
            );
        }
        Err(e) => {
            kmsg(&format!(
                "step 5c: modprobe failed pci_device={pci_device} modules={modules} error={e}"
            ));
            warn!(
                pci_device = %pci_device,
                pci_path = %pci_path,
                modalias = %alias,
                modules = %modules,
                error = %e,
                "failed to execute modprobe for PCI modalias; continuing boot"
            );
        }
    }
}

async fn modprobe_kvm_module(module: &str) {
    kmsg(&format!("step 5c: about to modprobe {module}"));
    info!(module, "about to load KVM CPU module");

    match run_modprobe(&[module]).await {
        Ok(output) if output.status.success() => {
            kmsg(&format!("step 5c: modprobe complete module={module}"));
            info!(module, "KVM CPU module loaded");
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            kmsg(&format!(
                "step 5c: modprobe skipped module={module} status={}",
                output.status
            ));
            warn!(
                module,
                status = %output.status,
                stderr = %stderr.trim(),
                "KVM CPU module load skipped"
            );
        }
        Err(e) => {
            kmsg(&format!(
                "step 5c: modprobe failed module={module} error={e}"
            ));
            warn!(
                module,
                error = %e,
                "failed to execute modprobe for KVM CPU module; continuing boot"
            );
        }
    }
}

fn node_configured_from_state() -> bool {
    let marker = std::path::Path::new("/var/lib/katana/node-configured");
    if marker.exists() {
        info!(path = %marker.display(), "node-configured marker found on STATE");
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // ── -1. Initrd detection (Talos-style single binary) ───────────────────
    if std::path::Path::new("/rootfs.squashfs").exists() {
        initrd::run(); // never returns
    }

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

    // Reset printk console level immediately.  katana-loader suppresses it
    // to "1 4 1 7" (emergency-only) during the installer prompt so kernel log
    // spam doesn't corrupt the UI — that level persists across execv() into us.
    // All info! logs use KERN_INFO (level 6), which is below the threshold of 1
    // and would be silently dropped on both consoles until we reset it here.
    let _ = std::fs::write("/proc/sys/kernel/printk", "7 4 1 7\n");

    // Direct kmsg write at KERN_NOTICE (5) — visible even if the printk reset
    // above or the tracing subscriber has not taken full effect yet.
    kmsg("PID 1 started (controller architecture) — printk reset to 7");
    info!(
        pid = pid.as_raw(),
        "katana-init: PID 1 running (controller architecture)"
    );

    // ── 2a. Mount /run before creating PID-1 runtime state ─────────────────
    if let Err(e) = mounts::setup_run() {
        error!(error = %e, "failed to mount /run tmpfs");
        return Err(e.into());
    }

    // ── 2b. Tighten /run/katana permissions BEFORE any controller runs ─────
    // Several files under /run/katana trigger privileged operations
    // (install-pending → disk wipe, poweroff-requested → power off, etc.)
    // so the directory and those files must be 0700/0600 before anything
    // else is allowed to write into them.
    runfs::init();

    // ── Boot sequencer ─────────────────────────────────────────────────────
    let seq = Arc::new(sequencer::Sequencer::new());
    seq.transition(sequencer::Phase::Initialize);

    // ── A/B rollback: check boot failure counter ──────────────────────────
    let boot_failures = check_and_increment_boot_failures();
    if boot_failures >= 3 {
        warn!(
            boot_failures,
            "boot failure limit reached — requesting slot swap"
        );
        match katana_bootloader::detect() {
            Ok(bl) => {
                if let Err(e) = bl.set_next_slot(katana_bootloader::Slot::B).await {
                    warn!(error = %e, "bootloader: failed to set next slot");
                }
            }
            Err(e) => warn!(error = %e, "bootloader: cannot request slot swap"),
        }
    }

    // ── 3. Mount essential filesystems ─────────────────────────────────────
    kmsg("step 3: mounting essential filesystems");
    if let Err(e) = mounts::setup() {
        error!(error = %e, "filesystem mount failed");
        return Err(e.into());
    }
    kmsg("step 3: mounts complete");

    // ── 4. Mount STATE partition (/var/lib/katana) ─────────────────────────
    kmsg("step 4: locating STATE partition");
    // StorageController: ensure the full writable dir tree exists before any
    // service controller attempts to start.  This is a one-shot synchronous
    // operation — state must be mounted before PKI reads/writes its files.
    if !mounts::mount_state() {
        seq.transition(sequencer::Phase::Install);
        let early_cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
        let install_disk = early_cmdline
            .split_whitespace()
            .find_map(|t| t.strip_prefix("katana.install.disk=").map(str::to_string));
        let unattended_install = early_cmdline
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
                    katana_installer::run()
                }
            }
        };

        if let Some(dev) = chosen_dev {
            if !mounts::mount_state() {
                warn!(device = %dev, "STATE mount failed after formatting — running ephemeral");
                mounts::setup_ephemeral_dirs();
            } else {
                info!(device = %dev, "STATE disk installed and mounted");
            }
        } else {
            warn!("no STATE disk selected — running with ephemeral storage");
            mounts::setup_ephemeral_dirs();
        }
        seq.transition(sequencer::Phase::Bootstrap);
    } else {
        info!("persistent STATE partition active");
    }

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

    // ── 5a. Start early-boot dashboard ─────────────────────────────────────
    // The dashboard must be visible while network and PKI are still pending,
    // so keep it outside ServiceReconciler dependency management.
    if let Err(e) = spawn_katana_dashboard() {
        warn!(error = %e, "failed to spawn early-boot dashboard");
    }

    // ── 5a. Apply staged machine config ────────────────────────────────────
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

    // ── 5a2. Execute staged upgrade ─────────────────────────────────────────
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

    // ── 5b. Read kernel cmdline flags ──────────────────────────────────────
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let dev_mode = cmdline.split_whitespace().any(|t| t == "katana.dev=1");
    let maintenance_mode = cmdline
        .split_whitespace()
        .any(|t| t == "katana.maintenance=1");

    seq.transition(sequencer::Phase::Bootstrap);

    // ── 5c. Load PCI hardware modules (NIC, storage) ───────────────────────
    kmsg("step 5c: PCI modalias scan — loading NIC/storage modules");
    info!("katana-init: mounts OK — scanning PCI devices for driver modules");
    if let Ok(pci_devs) = std::fs::read_dir("/sys/bus/pci/devices") {
        for dev_entry in pci_devs.flatten() {
            let pci_path = dev_entry.path();
            let pci_device = dev_entry.file_name().to_string_lossy().to_string();
            let modalias_path = pci_path.join("modalias");
            if let Ok(alias) = std::fs::read_to_string(&modalias_path) {
                let alias = alias.trim();
                if !alias.is_empty() {
                    modprobe_pci_modalias(alias, &pci_device, &pci_path).await;
                }
            }
        }
        info!("PCI modalias scan complete — NIC/storage modules loaded");
    }
    kmsg("step 5c: loading KVM CPU modules for nested virtualization");
    for kmod in &["kvm", "kvm_intel", "kvm_amd"] {
        modprobe_kvm_module(kmod).await;
    }

    // ── 5d. Create the service registry ────────────────────────────────────
    kmsg("step 5d: creating service registry; katana-network owns network controllers");
    info!("katana-init: network stack delegated to katana-network service");
    let registry = Registry::new();

    let mut katana_network_child = Some(spawn_katana_network().map_err(|e| {
        error!(error = %e, "failed to spawn katana-network");
        anyhow::anyhow!("katana-network: {e}")
    })?);

    // PowerController: /dev/input/event* → KEY_POWER → sync + ACPI power-off.
    // Runs on a dedicated OS thread; evdev reads are blocking.
    controllers::power::spawn();

    // ── 5e. Bootstrap PKI — wait for address assignment (45s escape hatch) ──
    //
    // PKI must run AFTER DHCP so the real node IP is included in the server
    // cert SAN.  katana-network writes /run/katana/network/address-assigned
    // once DHCP has configured an address.
    //
    // Escape hatch: if no address arrives within PKI_NETWORK_TIMEOUT_SECS the
    // boot loop MUST NOT block forever.  We log a WARN, mark the node as
    // network-degraded, and continue — PKI bootstrap runs without a network
    // SAN (localhost only).  This keeps bare-metal boards with no cable and
    // VMs without a valid DHCP scope usable via the loopback maintenance API.
    //
    // Skip in dev mode (no mTLS).
    let first_boot_pki = if dev_mode {
        warn!("katana.dev=1 — skipping PKI bootstrap, services will run WITHOUT mTLS");
        false
    } else {
        info!(
            timeout_secs = PKI_NETWORK_TIMEOUT_SECS,
            "katana-init: waiting for DHCP address before PKI bootstrap"
        );
        let address_marker = std::path::Path::new("/run/katana/network/address-assigned");
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_secs(PKI_NETWORK_TIMEOUT_SECS);
        let network_ready = loop {
            if address_marker.exists() {
                break true;
            }
            if tokio::time::Instant::now() >= deadline {
                let msg = format!(
                    "WARN: network address discovery timed out after {PKI_NETWORK_TIMEOUT_SECS}s \
                     — maintenance API will bind loopback only; proceeding with localhost-only PKI"
                );
                kmsg(&msg);
                warn!(
                    timeout_secs = PKI_NETWORK_TIMEOUT_SECS,
                    "network address timed out — entering loopback-only degraded boot mode"
                );
                runfs::write_secure("network-degraded", "1");
                // Spawn dashboard immediately so the display is always active.
                if let Err(e) = spawn_katana_dashboard() {
                    warn!(error = %e, "escape hatch: failed to spawn dashboard after network timeout");
                }
                break false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        };

        if network_ready {
            let address = std::fs::read_to_string(address_marker).unwrap_or_default();
            info!(address = %address.trim(), "DHCP address assigned — proceeding with PKI bootstrap");
        } else {
            info!("no network address assigned — PKI bootstrap will use localhost SAN only");
        }

        match pki::bootstrap() {
            Ok(first_boot) => {
                let node_configured = node_configured_from_state();
                if first_boot && !node_configured {
                    info!("PKI bootstrapped — first boot — auto-entering maintenance mode");
                } else if first_boot {
                    info!(
                        "PKI bootstrapped — operator CA installed (node pre-configured) — mTLS active"
                    );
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

    // ── 5f. Write platform info ─────────────────────────────────────────────
    // Now that the address is assigned, detect the platform and write its metadata.
    {
        let platform = katana_platform::detect();
        info!(platform = platform.name(), "platform detected");
        if let Ok(mut info) = platform.platform_info().await {
            let kvm_probe = katana_platform::probe_kvm();
            info.kvm_available = kvm_probe.available;

            if kvm_probe.available {
                info!("KVM hardware acceleration is ACTIVE");
            } else {
                warn!(
                    reason = %kvm_probe.reason.as_deref().unwrap_or("unknown"),
                    "KVM hardware acceleration UNAVAILABLE - microVMs will use slow software emulation"
                );
            }

            match serde_json::to_vec(&info) {
                Ok(bytes) => {
                    let _ = std::fs::create_dir_all("/run/katana");
                    let _ = std::fs::write("/run/katana/platform-info.json", bytes);
                    info!(
                        platform = %info.platform,
                        kvm_available = info.kvm_available,
                        "platform info written to /run/katana/platform-info.json"
                    );
                }
                Err(e) => warn!(error = %e, "failed to serialize platform info"),
            }
        }
    }

    // ── 6. Install zombie reaper ────────────────────────────────────────────
    let reaper_rx = reaper::install().map_err(|e| {
        error!(error = %e, "reaper install failed");
        anyhow::anyhow!("reaper: {e}")
    })?;

    // ── 7. Create ServiceReconciler ─────────────────────────────────────────
    let node_configured = node_configured_from_state();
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
        let timeout = katana_common::machine_config::parse_machine_config(
            &std::fs::read_to_string("/etc/katana/config.yaml").unwrap_or_default(),
        )
        .ok()
        .and_then(|c| c.machine.watchdog_timeout_secs);
        timeout.map(watchdog::spawn)
    };

    let extensions_dir = katana_common::machine_config::parse_machine_config(
        &std::fs::read_to_string("/etc/katana/config.yaml").unwrap_or_default(),
    )
    .ok()
    .and_then(|c| c.machine.extensions_dir)
    .unwrap_or_else(|| "/etc/katana/extensions.d".to_string());

    let extension_specs = controllers::service_reconciler::load_extension_services(&extensions_dir);

    let mut reconciler = controllers::service_reconciler::ServiceReconciler::new(
        reaper_rx,
        Arc::clone(&registry),
        effective_maintenance,
    );
    if let Some(child) = katana_network_child.take() {
        reconciler.adopt_running_child("katana-network", child);
    }
    reconciler.add_extension_services(extension_specs);

    // ── 8. Start control socket + sequencer ────────────────────────────────
    kmsg("step 8: ServiceReconciler created — starting control socket");
    control::spawn();
    // In maintenance mode the phase stays at Maintenance — the node is waiting
    // for an operator to push config via the maintenance API.  It only advances
    // to Install (when install-pending is detected) or to Running (after a
    // configured reboot).  Do NOT overwrite Maintenance with Running here.
    if !effective_maintenance {
        seq.transition(sequencer::Phase::Running);
        kmsg("step 8: boot phase Running — entering main service reconcile loop");
    } else {
        kmsg("step 8: maintenance mode — phase stays Maintenance, waiting for ApplyConfig");
    }

    // ── A/B boot confirmation ──────────────────────────────────────────────
    {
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
                    info!(slot = %current_slot, "bootloader: slot confirmed and committed");
                }
                let _ = std::fs::write("/run/katana/boot-attempts", "0");
            }
            Err(e) => {
                warn!(error = %e, "bootloader not detected — skipping boot confirmation");
            }
        }
    }

    // ── 9. Enter service reconciler ─────────────────────────────────────────
    kmsg("step 9: reached — entering service reconciler");

    // ── 10. Run reconciler + OS signals ────────────────────────────────────
    let mut poweroff_requested = false;
    let reboot_triggered = tokio::select! {
        result = reconciler.run() => {
            if let Err(e) = result {
                error!(error = %e, "service reconciler exited with error");
            }
            false
        }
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
        result = watch_ctrl_alt_delete() => {
            if let Err(e) = result {
                error!(error = %e, "Ctrl+Alt+Delete signal handler failed");
                false
            } else {
                info!("Ctrl+Alt+Delete received — syncing and rebooting");
                do_reboot()
            }
        }
        _ = watch_reboot_after_apply() => {
            info!("apply-config reboot signal received — rebooting to apply new config");
            reconciler.stop_all();
            reconciler.sigterm_all();
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            reconciler.poll_children();
            reconciler.sigkill_all();
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            reconciler.poll_children();
            true
        }
        _ = watch_poweroff_requested() => {
            info!("power button pressed — initiating graceful power-off");
            poweroff_requested = true;
            false
        }
        disk = watch_install_pending() => {
            // Write directly to /dev/kmsg before anything else so this is
            // visible even if the serial console loglevel is suppressed.
            kmsg(&format!("INSTALL TRIGGERED: disk={disk} — stopping services and running full installer"));
            info!(disk = %disk, "disk install triggered by config — stopping services");
            seq.transition(sequencer::Phase::Install);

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

            // Read the operator config staged by ApplyConfig to /run/katana/install-config
            // (/run is always tmpfs — writable on both live ISO and disk-booted nodes).
            // Falls back to /etc/katana/config.yaml if the staged copy is absent.
            let config_yaml = std::fs::read_to_string("/run/katana/install-config")
                .or_else(|_| std::fs::read_to_string("/etc/katana/config.yaml"))
                .unwrap_or_default();

            let extra_args: Vec<String> = katana_common::machine_config::parse_machine_config(
                &config_yaml,
            )
            .ok()
            .map(|c| c.machine.install.map(|i| i.extra_kernel_args).unwrap_or_default())
            .unwrap_or_default();

            match katana_installer::run_full_install(&disk, &config_yaml, &extra_args) {
                Ok(()) => {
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
    };

    if reboot_triggered {
        do_reboot();
    }

    // ── 11. Graceful shutdown ───────────────────────────────────────────────
    seq.transition(sequencer::Phase::Shutdown);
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
    if std::path::Path::new(reset_path).exists() {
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

    if poweroff_requested {
        info!("executing ACPI power-off (LINUX_REBOOT_CMD_POWER_OFF)");
        unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF) };
    }
    Ok(())
}

// ── Signal watchers ───────────────────────────────────────────────────────────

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

async fn watch_poweroff_requested() {
    let path = std::path::Path::new("/run/katana/poweroff-requested");
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(500));
    loop {
        interval.tick().await;
        if path.exists() {
            let _ = std::fs::remove_file(path);
            return;
        }
    }
}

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

async fn watch_ctrl_alt_delete() -> anyhow::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut sigint =
        signal(SignalKind::interrupt()).map_err(|e| anyhow::anyhow!("SIGINT handler: {e}"))?;
    sigint.recv().await;
    unsafe {
        libc::sync();
        libc::reboot(libc::LINUX_REBOOT_CMD_RESTART);
    }
    Ok(())
}

async fn watch_install_pending() -> String {
    let path = std::path::Path::new("/run/katana/install-pending");
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
    let mut ticks: u64 = 0;
    kmsg("watch_install_pending: started — polling /run/katana/install-pending every 1s");
    loop {
        interval.tick().await;
        ticks += 1;
        // Periodic breadcrumb every 30s so we can confirm the poller is alive.
        if ticks.is_multiple_of(30) {
            kmsg(&format!(
                "watch_install_pending: still waiting ({ticks}s elapsed, file not found yet)"
            ));
        }
        if let Ok(disk) = std::fs::read_to_string(path) {
            let disk = disk.trim().to_string();
            if !disk.is_empty() {
                kmsg(&format!(
                    "watch_install_pending: FOUND disk={disk} — triggering installer"
                ));
                info!(disk, "watch_install_pending: install-pending file found");
                let _ = std::fs::remove_file(path);
                return disk;
            }
        }
    }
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
        let msg = format!("<3>katana-init: reboot(2) failed ({errno}) — trying sysrq-trigger\n");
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
