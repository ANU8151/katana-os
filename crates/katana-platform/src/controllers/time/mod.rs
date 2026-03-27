//! Time controllers (Talos-style).
//!
//! - [`TimeSyncController`] — monitors NTP sync status, clock offset, adjtime state.

mod sync;

pub use sync::TimeSyncController;

use serde::{Deserialize, Serialize};

pub const RES_TIME_STATUS: &str = "TimeStatus";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeStatusSpec {
    /// Whether the system clock is synchronized via NTP.
    pub synced: bool,
    /// NTP server in use.
    pub ntp_server: String,
    /// Clock offset from NTP reference in milliseconds.
    pub offset_ms: f64,
    /// Adjtime state from /etc/adjtime (UTC or LOCAL).
    pub adjtime_mode: String,
    /// Epoch seconds of last successful sync.
    pub last_sync_epoch: u64,
    /// Boot time in epoch seconds.
    pub boot_time_epoch: u64,
}
