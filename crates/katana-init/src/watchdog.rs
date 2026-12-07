//! Hardware watchdog timer integration.
//!
//! Opens `/dev/watchdog`, sets the timeout, and feeds it every `timeout/2`
//! seconds. On graceful shutdown the magic character `'V'` is written to
//! `/dev/watchdog` before dropping the file handle, which disarms the
//! watchdog without triggering a reboot.
//!
//! Requires the `watchdog_timeout_secs` field in MachineConfig to be set.

#![allow(unsafe_code)] // ioctl WDIOC_SETTIMEOUT — no safe wrapper

use std::io::Write as IoWrite;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

use tracing::{info, warn};

// ioctl codes for /dev/watchdog (from <linux/watchdog.h>).
// WDIOC_SETTIMEOUT  = _IOWR(WATCHDOG_IOCTL_BASE, 6, int) = 0xC0045706
// WDIOC_KEEPALIVE   = _IO(WATCHDOG_IOCTL_BASE, 1)         = 0x00005701
const WDIOC_SETTIMEOUT: libc::Ioctl = 0xC004_5706_u32 as libc::Ioctl;

/// Spawn the watchdog keepalive task.
///
/// `timeout_secs` — how many seconds the watchdog waits for a keepalive before
///                  triggering a reset.
///
/// Returns a `tokio::sync::oneshot::Sender<()>` that, when dropped or sent to,
/// causes the task to perform a magic-close (disarm) of the watchdog before
/// exiting.
pub fn spawn(timeout_secs: u32) -> tokio::sync::oneshot::Sender<()> {
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();

    tokio::spawn(async move {
        let dev_path = "/dev/watchdog";

        // Open with O_WRONLY | O_CLOEXEC.
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(dev_path)
        {
            Ok(f) => f,
            Err(e) => {
                warn!(error = %e, "watchdog: cannot open {dev_path} — hardware watchdog disabled");
                return;
            }
        };

        // Set the timeout via ioctl WDIOC_SETTIMEOUT.
        let mut t = timeout_secs as libc::c_int;
        let ret = unsafe {
            libc::ioctl(
                std::os::unix::io::AsRawFd::as_raw_fd(&file),
                WDIOC_SETTIMEOUT,
                &mut t as *mut libc::c_int,
            )
        };
        if ret < 0 {
            let errno = std::io::Error::last_os_error();
            warn!(error = %errno, "watchdog: WDIOC_SETTIMEOUT failed — continuing with default timeout");
        } else {
            info!(timeout_secs = t, "watchdog: timeout set");
        }

        let feed_interval = Duration::from_secs((timeout_secs / 2).max(1) as u64);
        info!(
            timeout_secs,
            feed_interval_secs = feed_interval.as_secs(),
            "watchdog: keepalive started"
        );

        let mut interval = tokio::time::interval(feed_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        tokio::pin!(stop_rx);

        loop {
            tokio::select! {
                _ = interval.tick() => {
                    // Feed the watchdog by writing any byte.
                    if let Err(e) = file.write_all(b"1") {
                        warn!(error = %e, "watchdog: feed write failed");
                    }
                }
                _ = &mut stop_rx => {
                    // Magic-close: write 'V' to disarm before the fd is closed.
                    info!("watchdog: disarming (magic close)");
                    let _ = file.write_all(b"V");
                    return;
                }
            }
        }
    });

    stop_tx
}
