use evdev::{EventSummary, KeyCode};
use tracing::{info, warn};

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
    std::thread::Builder::new()
        .name("power-ctrl".into())
        .spawn(run_blocking)
        .ok();
}

fn run_blocking() {
    info!("PowerController: scanning /dev/input for power button device");
    loop {
        match find_power_button() {
            Some(mut dev) => {
                let name = dev.name().unwrap_or("unknown").to_string();
                info!(device = %name, "PowerController: monitoring power button (KEY_POWER=116)");
                loop {
                    match dev.fetch_events() {
                        Err(e) => {
                            warn!(error = %e, "PowerController: event read error — rescanning");
                            break; // break inner loop; outer loop will rescan /dev/input
                        }
                        Ok(events) => {
                            for ev in events {
                                if let EventSummary::Key(_, KeyCode::KEY_POWER, 1) =
                                    ev.destructure()
                                {
                                    handle_power_press();
                                    return; // shutdown initiated; thread exits
                                }
                            }
                        }
                    }
                }
            }
            None => {
                // No power-button device found yet (e.g. USB button not yet enumerated).
                // Sleep briefly and retry; the ACPI button typically appears at boot.
                std::thread::sleep(std::time::Duration::from_secs(5));
            }
        }
    }
}

fn handle_power_press() {
    info!("PowerController: KEY_POWER pressed — requesting graceful power-off");
    let _ = std::fs::create_dir_all("/run/katana");
    let _ = std::fs::write("/run/katana/poweroff-requested", "1");
}

/// Scan `/dev/input/event*` and return the first device that reports
/// `KEY_POWER` (evdev capability code 116) in its key bitmap.
fn find_power_button() -> Option<evdev::Device> {
    let entries = std::fs::read_dir("/dev/input").ok()?;
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with("event") {
            continue;
        }
        let Ok(dev) = evdev::Device::open(entry.path()) else {
            continue;
        };
        if dev
            .supported_keys()
            .is_some_and(|keys| keys.contains(KeyCode::KEY_POWER))
        {
            return Some(dev);
        }
    }
    None
}
