//! TimeSyncController — monitors NTP sync status, offset, and adjtime state.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::debug;

use katana_common::machine_config::MachineSpec;
use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{TimeStatusSpec, RES_TIME_STATUS};

pub struct TimeSyncController {
    store: Arc<ResourceStore>,
}

impl TimeSyncController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

/// Check if ntpd is running and read its sync status.
fn read_ntp_status() -> (bool, String, f64) {
    // Try busybox ntpd: check if process is alive.
    let running = std::process::Command::new("pgrep")
        .args(["-x", "ntpd"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    // Read NTP server from MachineConfig resource or default.
    let server = "pool.ntp.org".to_string();

    // Try to measure offset via ntpd -q (query only).
    let offset = std::process::Command::new("/bin/busybox")
        .args(["ntpd", "-d", "-n", "-q", "-p", &server])
        .output()
        .ok()
        .and_then(|o| {
            let stderr = String::from_utf8_lossy(&o.stderr);
            // ntpd -d prints "offset:X.XXX" or similar.
            stderr
                .lines()
                .find_map(|line| {
                    line.find("offset:")
                        .map(|pos| &line[pos + 7..])
                        .and_then(|s| s.split_whitespace().next())
                        .and_then(|s| s.parse::<f64>().ok())
                })
                .map(|secs| secs * 1000.0)
        })
        .unwrap_or(0.0);

    (running, server, offset)
}

/// Read adjtime mode from /etc/adjtime.
fn read_adjtime_mode() -> String {
    std::fs::read_to_string("/etc/adjtime")
        .unwrap_or_default()
        .lines()
        .nth(2)
        .unwrap_or("UTC")
        .trim()
        .to_string()
}

fn read_boot_time() -> u64 {
    std::fs::read_to_string("/proc/stat")
        .unwrap_or_default()
        .lines()
        .find_map(|line| {
            line.strip_prefix("btime ")
                .and_then(|s| s.trim().parse::<u64>().ok())
        })
        .unwrap_or(0)
}

#[async_trait]
impl Controller for TimeSyncController {
    fn name(&self) -> &'static str {
        "time.sync"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_TIME_STATUS]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let key = ResourceKey::global("MachineConfig", "current");
        let machine_spec = self.store.get_typed::<MachineSpec>(&key).await;

        let ntp_server = machine_spec
            .as_ref()
            .and_then(|s| s.time.servers.first().cloned())
            .unwrap_or_else(|| "pool.ntp.org".to_string());

        let (synced, _default_server, offset_ms) = read_ntp_status();
        let adjtime_mode = read_adjtime_mode();
        let boot_time_epoch = read_boot_time();

        let now_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let spec = TimeStatusSpec {
            synced,
            ntp_server,
            offset_ms,
            adjtime_mode,
            last_sync_epoch: if synced { now_epoch } else { 0 },
            boot_time_epoch,
        };

        debug!(controller = "time.sync", synced, offset_ms, "time status");

        let phase = if synced { "synced" } else { "unsynced" };
        let _ = self
            .store
            .put_typed(
                ResourceKey::global(RES_TIME_STATUS, "current"),
                phase,
                &spec,
            )
            .await;

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)))
    }
}
