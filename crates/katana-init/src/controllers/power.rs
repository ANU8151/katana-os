use evdev::{EventSummary, KeyCode};
use tracing::{error, info, warn};

/// PowerController — watches `/dev/input/event*` for the physical power button.
///
/// Runs on a dedicated OS thread; `evdev::Device::fetch_events()` is a
/// blocking call so we must not run it on the tokio executor.
///
/// On `KEY_POWER` (code 116) press (value == 1):
///   1. Logs the event via `tracing::info!` → KmsgLayer → `/dev/kmsg`.
///   2. Writes `/run/katana/poweroff-requested` so the main `tokio::select!`
///      loop wakes, runs the graceful service shutdown, and calls
///      `LINUX_REBOOT_CMD_POWER_OFF`.
pub fn spawn() {
    if let Err(e) = std::thread::Builder::new()
        .name("power-ctrl".into())
        .spawn(run_blocking)
    {
        error!(error = %e, "PowerController: failed to spawn OS thread");
    }
}

fn run_blocking() {
    // Retry loop: devtmpfs may not have populated /dev/input/event* yet when
    // katana-init starts. Scan every 1 s until a KEY_POWER device appears.
    loop {
        info!("PowerController: scanning /dev/input for KEY_POWER (116) device...");
        match find_power_button() {
            Some((path, mut dev)) => {
                info!(device = %path, "PowerController: successfully bound to power button device");
                // Inner event loop — runs until the device disappears or errors.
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
                                    handle_power_press();
                                    return; // shutdown initiated; thread exits cleanly
                                }
                            }
                        }
                    }
                }
            }
            None => {
                // No KEY_POWER device visible yet — sleep and retry.
                // 1 s is short enough that the button is reachable within one
                // second of the ACPI device node appearing in devtmpfs.
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
    }
}

fn handle_power_press() {
    info!("PowerController: KEY_POWER pressed — requesting graceful power-off");
    let _ = std::fs::create_dir_all("/run/katana");
    let _ = std::fs::write("/run/katana/poweroff-requested", "1");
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
