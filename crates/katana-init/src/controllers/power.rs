#![allow(unsafe_code)]

use evdev::{EventSummary, KeyCode};
use tracing::{info, warn};

/// PowerController — watches `/dev/input/event*` for the physical power button.
///
/// Runs on a dedicated OS thread; `evdev::Device::fetch_events()` is a
/// blocking call so we must not run it on the tokio executor.
///
/// On `KEY_POWER` (code 116) press (value == 1):
///   1. Logs the event via `tracing::info!` → KmsgLayer → `/dev/kmsg`.
///   2. Queues PID1's normal graceful power-off path.
pub fn spawn(host_control_tx: tokio::sync::mpsc::Sender<crate::control::HostControlCommand>) {
    // evdev 0.13 has no tokio feature, so we cannot use into_event_stream().
    // spawn_blocking hands the closure to tokio's dedicated blocking thread pool,
    // keeping the async executor free. The JoinHandle is intentionally dropped —
    // the thread runs until a real KEY_POWER press is seen or the process exits.
    drop(tokio::task::spawn_blocking(move || {
        run_blocking(host_control_tx)
    }));
}

fn run_blocking(host_control_tx: tokio::sync::mpsc::Sender<crate::control::HostControlCommand>) {
    // Outer retry loop: devtmpfs may not have populated /dev/input/event* yet
    // when katana-init starts. Scan every 1 s until a KEY_POWER device appears.
    loop {
        info!("PowerController: scanning /dev/input for KEY_POWER (116) device...");
        match find_power_button() {
            Some((path, mut dev)) => {
                info!(device = %path, "PowerController: successfully bound to power button device");

                // Drain any events already queued in the kernel buffer before
                // we started watching. QEMU's ACPI stack generates a phantom
                // KEY_POWER=1 notification during ACPI initialisation (~13 s
                // into boot). We switch to non-blocking mode, consume every
                // pending event (discarding all of them), then restore blocking
                // mode. Only events arriving AFTER the drain are real presses.
                drain_stale_events(&mut dev, &path);

                info!(device = %path,
                    "PowerController: listening for KEY_POWER press (stale events drained)");

                // Inner event loop — blocks until a real event arrives.
                loop {
                    match dev.fetch_events() {
                        Err(e) => {
                            warn!(error = %e, device = %path,
                                "PowerController: event read error — rescanning /dev/input");
                            break; // re-enter outer scan loop
                        }
                        Ok(events) => {
                            for ev in events {
                                if let EventSummary::Key(_, KeyCode::KEY_POWER, 1) =
                                    ev.destructure()
                                {
                                    handle_power_press(&host_control_tx);
                                    return; // shutdown initiated; thread exits cleanly
                                }
                            }
                        }
                    }
                }
            }
            None => {
                // No KEY_POWER device visible yet — sleep and retry.
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
    }
}

/// Discard all events currently queued in the kernel buffer for `dev`.
///
/// Temporarily sets `O_NONBLOCK` so that `fetch_events()` returns
/// `WouldBlock` once the buffer is empty rather than blocking forever.
/// Restores blocking mode before returning so the caller can do a normal
/// blocking event loop.
fn drain_stale_events(dev: &mut evdev::Device, path: &str) {
    if let Err(e) = dev.set_nonblocking(true) {
        warn!(error = %e, device = %path,
            "PowerController: could not set O_NONBLOCK for drain — stale events not purged");
        return;
    }

    let mut drained = 0usize;
    loop {
        match dev.fetch_events() {
            Ok(events) => drained += events.count(),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }

    if let Err(e) = dev.set_nonblocking(false) {
        warn!(error = %e, device = %path,
            "PowerController: could not restore blocking mode after drain");
    }

    if drained > 0 {
        info!(device = %path, drained, "PowerController: discarded stale boot events");
    }
}

fn handle_power_press(
    host_control_tx: &tokio::sync::mpsc::Sender<crate::control::HostControlCommand>,
) {
    info!("PowerController: KEY_POWER pressed — queued graceful power-off");
    if let Err(error) = host_control_tx.blocking_send(crate::control::HostControlCommand::Poweroff)
    {
        warn!(%error, "PowerController: PID1 host control channel closed");
    }
}

/// Scan `/dev/input/event*` and return the path and device for the first entry
/// that reports `KEY_POWER` (evdev capability code 116) in its key bitmap.
fn find_power_button() -> Option<(String, evdev::Device)> {
    let entries = std::fs::read_dir("/dev/input").ok()?;
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with("event") {
            continue;
        }
        let path = entry.path();
        let path_str = path.to_string_lossy().into_owned();
        let Ok(dev) = evdev::Device::open(&path) else {
            continue;
        };
        if dev
            .supported_keys()
            .is_some_and(|keys| keys.contains(KeyCode::KEY_POWER))
        {
            return Some((path_str, dev));
        }
    }
    None
}
