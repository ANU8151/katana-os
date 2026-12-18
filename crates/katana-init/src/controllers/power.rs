use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use evdev::{EventSummary, InputEvent, KeyCode};
use tracing::{info, warn};

use crate::control::HostControlCommand;
use tokio::sync::mpsc::Sender;

/// Watch every evdev device reporting KEY_POWER. A keyboard and an ACPI
/// button can expose separate devices, and either can arrive late at boot.
pub fn spawn(host_control_tx: Sender<HostControlCommand>) {
    drop(tokio::task::spawn_blocking(move || {
        run_blocking(host_control_tx)
    }));
}

fn run_blocking(host_control_tx: Sender<HostControlCommand>) {
    let mut devices = HashMap::new();
    let mut next_scan = Instant::now();
    info!("PowerController: scanning /dev/input for KEY_POWER (116) devices");
    while !host_control_tx.is_closed() {
        if Instant::now() >= next_scan {
            scan_power_buttons(&mut devices);
            next_scan = Instant::now() + Duration::from_secs(1);
        }
        let mut pressed = false;
        devices.retain(|path, device| match device.fetch_events() {
            Ok(events) => {
                pressed |= power_pressed(events);
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => true,
            Err(error) => {
                warn!(%error, device = %path.display(), "PowerController: input device disconnected");
                false
            }
        });
        if pressed {
            queue_poweroff(&host_control_tx);
            return; // A single power transition is sufficient for this boot.
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn power_pressed(events: impl IntoIterator<Item = InputEvent>) -> bool {
    events.into_iter().any(|event| {
        matches!(
            event.destructure(),
            EventSummary::Key(_, KeyCode::KEY_POWER, 1)
        )
    })
}

fn queue_poweroff(host_control_tx: &Sender<HostControlCommand>) {
    info!("PowerController: KEY_POWER pressed — queued graceful power-off");
    if let Err(error) = host_control_tx.blocking_send(HostControlCommand::Poweroff) {
        warn!(%error, "PowerController: PID1 host control channel closed");
    }
}

fn scan_power_buttons(devices: &mut HashMap<PathBuf, evdev::Device>) {
    let Ok(entries) = std::fs::read_dir("/dev/input") else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_name().to_string_lossy().starts_with("event") || devices.contains_key(&path)
        {
            continue;
        }
        let Ok(mut device) = evdev::Device::open(&path) else {
            continue;
        };
        if !device
            .supported_keys()
            .is_some_and(|keys| keys.contains(KeyCode::KEY_POWER))
        {
            continue;
        }
        if let Err(error) = device.set_nonblocking(true) {
            warn!(%error, device = %path.display(), "PowerController: could not set nonblocking mode");
            continue;
        }
        // Discard events queued during discovery, including boot-time events.
        while let Ok(events) = device.fetch_events() {
            if events.count() == 0 {
                break;
            }
        }
        info!(device = %path.display(), "PowerController: listening for KEY_POWER press");
        devices.insert(path, device);
    }
}

#[cfg(test)]
mod tests;
