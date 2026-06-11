#![allow(dead_code)]
#![allow(unsafe_code)] // dup(2) emergency fd fallback when all log files fail.
/// Rotating log writer.
///
/// Appends to `<log_dir>/<name>.log`. When the file exceeds `max_bytes`,
/// it rotates: `.log` → `.log.1` → `.log.2` → `.log.3` (older files deleted).
///
/// Writes from a child process pipe are forwarded by a background tokio task.
use std::io::{BufWriter, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::path::PathBuf;

use tracing::{info, warn};

const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024; // 10 MiB
const KEEP_ROTATIONS: u32 = 3;
const PERSISTENT_LOG_DIR: &str = "/var/log/katana";
const EPHEMERAL_LOG_DIR: &str = "/run/katana";

/// Open the best available log file for a service.
///
/// Prefers `/var/log/katana/<name>.log` (persistent, STATE-mounted).
/// Falls back to `/run/katana/<name>.log` (ephemeral tmpfs).
///
/// Also creates a symlink `/run/katana/<name>.log` → persistent path
/// when the persistent directory is available so other tools can always
/// find the log at the same tmpfs path.
pub fn open_log(name: &str) -> std::fs::File {
    let _ = std::fs::create_dir_all(EPHEMERAL_LOG_DIR);

    let persistent_dir = std::path::Path::new(PERSISTENT_LOG_DIR);
    let persistent_path = persistent_dir.join(format!("{name}.log"));
    let ephemeral_path = std::path::Path::new(EPHEMERAL_LOG_DIR).join(format!("{name}.log"));

    if std::fs::create_dir_all(persistent_dir).is_ok() {
        // Persistent dir available — use it and create symlink.
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&persistent_path);
        match file {
            Ok(f) => {
                // Create/update symlink in ephemeral dir → persistent path.
                let _ = std::fs::remove_file(&ephemeral_path);
                let _ = std::os::unix::fs::symlink(&persistent_path, &ephemeral_path);
                return f;
            }
            Err(e) => {
                warn!(path = %persistent_path.display(), error = %e, "log: cannot open persistent log — using ephemeral");
            }
        }
    }

    // Fallback: ephemeral tmpfs log.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&ephemeral_path)
        .unwrap_or_else(|_| {
            // Last resort: /dev/null.
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/null")
                .unwrap_or_else(|error| {
                    warn!(%error, "log: cannot open /dev/null — duplicating stderr");
                    duplicate_fd_as_file(2).unwrap_or_else(|| {
                        // fd 2 should exist for PID1/service processes. If it
                        // does not, construct a File from it anyway so callers
                        // receive a handle instead of panicking in early boot.
                        // SAFETY: this is an emergency fallback reached only
                        // after every filesystem-backed log target failed.
                        unsafe { std::fs::File::from_raw_fd(2) }
                    })
                })
        })
}

fn duplicate_fd_as_file(fd: RawFd) -> Option<std::fs::File> {
    // SAFETY: dup does not take ownership of fd and returns a new owned fd on
    // success.  The returned File owns only the duplicated descriptor.
    let duped = unsafe { libc::dup(fd) };
    if duped < 0 {
        return None;
    }
    // SAFETY: duped is a fresh owned file descriptor from dup(2).
    Some(unsafe { std::fs::File::from_raw_fd(duped) })
}

/// Rotate log files for `name` if they exceed `MAX_LOG_BYTES`.
///
/// Rotation sequence (highest to lowest):
///   .log.3 deleted
///   .log.2 → .log.3
///   .log.1 → .log.2
///   .log   → .log.1
pub fn rotate_if_needed(name: &str) {
    // Try persistent dir first, then ephemeral.
    for dir in &[PERSISTENT_LOG_DIR, EPHEMERAL_LOG_DIR] {
        let base = std::path::Path::new(dir).join(format!("{name}.log"));
        // Skip symlinks — rotating a symlink would break the link.
        if base.is_symlink() {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&base) else {
            continue;
        };
        if meta.len() < MAX_LOG_BYTES {
            continue;
        }
        // Rotate: shift .log.N → .log.N+1, then rename base → .log.1.
        for i in (1..KEEP_ROTATIONS).rev() {
            let from = base.with_extension(format!("log.{i}"));
            let to = base.with_extension(format!("log.{}", i + 1));
            let _ = std::fs::rename(&from, &to);
        }
        let oldest = base.with_extension(format!("log.{KEEP_ROTATIONS}"));
        let _ = std::fs::remove_file(&oldest);
        let backup = base.with_extension("log.1");
        if let Err(e) = std::fs::rename(&base, &backup) {
            warn!(name, error = %e, "log rotation rename failed");
        } else {
            info!(name, "log rotated");
        }
    }
}

/// Spawn a background task that copies lines from a child's stdout/stderr pipe
/// to the rotating log file, checking rotation every 256 KB of output.
pub fn spawn_pipe_forwarder(name: String, pipe: tokio::process::ChildStdout) {
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let persistent_path = PathBuf::from(PERSISTENT_LOG_DIR).join(format!("{name}.log"));
        let ephemeral_path = PathBuf::from(EPHEMERAL_LOG_DIR).join(format!("{name}.log"));

        let mut reader = BufReader::new(pipe).lines();
        let mut bytes_since_rotation: u64 = 0;

        while let Ok(Some(line)) = reader.next_line().await {
            // Open/reopen the file on each write batch so rotation takes effect.
            let path = if std::path::Path::new(PERSISTENT_LOG_DIR).exists() {
                &persistent_path
            } else {
                &ephemeral_path
            };

            let line_bytes = (line.len() + 1) as u64;
            bytes_since_rotation += line_bytes;

            // Append line.
            if let Ok(file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let mut writer = BufWriter::new(file);
                let _ = writeln!(writer, "{line}");
            }

            // Check rotation every 256 KB.
            if bytes_since_rotation >= 256 * 1024 {
                bytes_since_rotation = 0;
                let n = name.clone();
                tokio::task::spawn_blocking(move || rotate_if_needed(&n))
                    .await
                    .ok();
            }
        }
    });
}
