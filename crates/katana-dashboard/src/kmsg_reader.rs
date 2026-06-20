use std::io::BufRead;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use tokio::sync::mpsc;

use crate::dashboard::panels::log_panel::{LogEntry, LogLevel};

/// Spawn a dedicated OS thread that reads `/dev/kmsg` and forwards parsed entries.
///
/// Phase 1: non-blocking drain of the kernel ring buffer (last 50 entries).
/// Phase 2: blocking read — delivers each new message as it is written.
pub fn spawn(tx: mpsc::Sender<LogEntry>) {
    std::thread::Builder::new()
        .name("kmsg-reader".into())
        .spawn(move || read_loop(tx))
        .ok();
}

fn read_loop(tx: mpsc::Sender<LogEntry>) {
    // ── Phase 1: drain existing ring-buffer history (non-blocking) ───────────
    if let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/kmsg")
    {
        // SEEK_SET positions at the oldest record in the ring buffer.
        unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_SET) };

        let mut history: Vec<LogEntry> = Vec::with_capacity(256);
        let mut reader = std::io::BufReader::new(file);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if let Some(e) = parse(&line) {
                        history.push(e);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        // Send only the last 50 historical entries to avoid flooding the UI.
        let start = history.len().saturating_sub(50);
        for entry in history.into_iter().skip(start) {
            if tx.blocking_send(entry).is_err() {
                return;
            }
        }
    }

    // ── Phase 2: blocking tail of new messages ───────────────────────────────
    // Opening /dev/kmsg without seeking positions at the current end of the
    // ring buffer — only messages written after this open() are returned.
    let Ok(file) = std::fs::OpenOptions::new().read(true).open("/dev/kmsg") else {
        return;
    };

    let mut reader = std::io::BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if let Some(e) = parse(&line) {
                    if tx.blocking_send(e).is_err() {
                        break;
                    }
                }
            }
        }
    }
}

/// Parse one `/dev/kmsg` record.
///
/// Wire format: `<prio>,<seq>,<ts_usec>,<flags>;<message text>\n`
///
/// `prio & 0x07` gives the syslog severity (0=EMERG … 7=DEBUG).
fn parse(line: &str) -> Option<LogEntry> {
    // Split header from message on the first ';'.
    let (header, msg) = line.split_once(';')?;
    let prio: u8 = header.split(',').next()?.trim().parse().ok()?;

    let mut level = match prio & 0x07 {
        0..=3 => LogLevel::Error,
        4 => LogLevel::Warn,
        5 | 6 => LogLevel::Info,
        _ => LogLevel::Debug,
    };

    let message = msg.trim_end_matches('\n');
    if message.is_empty() {
        return None;
    }
    // Continuation lines (additional context printed by the kernel) start with
    // a leading space — skip them to keep the display clean.
    if message.starts_with(' ') {
        return None;
    }

    let (service, body) = extract_service(message);
    // The immutable universal kernel builds both Intel VMX and AMD SVM in.
    // On Intel hardware the upstream SVM probe logs its expected vendor
    // rejection at KERN_ERR. Keep the raw record, but present this one known
    // non-failure as informational in the operator dashboard.
    if service == "kvm_amd" && body.contains("isn't AMD or Hygon") {
        level = LogLevel::Info;
    }
    Some(LogEntry {
        timestamp: chrono::Utc::now(),
        service,
        level,
        message: body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn universal_kernel_amd_probe_on_intel_is_informational() {
        let entry = parse("3,1,1,-;kvm_amd: CPU 1 isn't AMD or Hygon\n").expect("kmsg entry");

        assert_eq!(entry.service, "kvm_amd");
        assert_eq!(entry.level, LogLevel::Info);
    }
}

/// Heuristically split `"service: rest"` out of a log message.
fn extract_service(msg: &str) -> (String, String) {
    if let Some((svc, rest)) = msg.split_once(": ") {
        let svc = svc.trim();
        // A service token has no spaces and is reasonably short.
        if !svc.is_empty() && !svc.contains(' ') && svc.len() <= 24 {
            return (svc.to_string(), rest.to_string());
        }
    }
    ("kernel".to_string(), msg.to_string())
}
