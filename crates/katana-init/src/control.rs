//! Unix socket control interface for katana-machine.
//!
//! Listens on `/run/katana/init.sock` and accepts line-based commands:
//!
//! ```text
//! list               → JSON array of ServiceEntry objects
//! start <name>       → {"ok":true,"message":"..."}
//! stop <name>        → {"ok":true,"message":"..."}
//! restart <name>     → {"ok":true,"message":"..."}
//! reboot             → {"ok":true,"message":"..."}
//! shutdown           → {"ok":true,"message":"..."}
//! poweroff           → {"ok":true,"message":"..."}
//! ```
//!
//! Communication with the ServiceManager supervision loop uses the filesystem:
//! - `list` reads `/run/katana/service-status.json` (written on every state change)
//! - `start`/`stop`/`restart` write `/run/katana/service-ctl/<cmd>/<service>` (polled each tick)

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tracing::{info, warn};

use crate::runfs;

const SOCK_PATH: &str = "/run/katana/init.sock";
const STATUS_FILE: &str = "/run/katana/service-status.json";

/// Spawn the control socket listener in a background task.
pub fn spawn() {
    tokio::spawn(async move {
        if let Err(e) = run().await {
            warn!(error = %e, "init control socket exited");
        }
    });
}

async fn run() -> anyhow::Result<()> {
    let _ = std::fs::remove_file(SOCK_PATH);
    std::fs::create_dir_all("/run/katana")?;
    let listener = UnixListener::bind(SOCK_PATH)?;
    info!(path = SOCK_PATH, "init control socket listening");

    loop {
        let (stream, _) = listener.accept().await?;

        tokio::spawn(async move {
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();

            if let Ok(Some(line)) = lines.next_line().await {
                let response = handle_command(line.trim());
                let _ = writer.write_all(response.as_bytes()).await;
            }
        });
    }
}

fn handle_command(line: &str) -> String {
    let mut parts = line.splitn(2, ' ');
    let cmd = parts.next().unwrap_or("").trim();
    let arg = parts.next().map(str::trim);

    match cmd {
        "list" => std::fs::read_to_string(STATUS_FILE).unwrap_or_else(|_| "[]".into()),

        "restart" | "stop" | "start" => {
            let name = match arg {
                Some(n) if !n.is_empty() => n,
                _ => return r#"{"ok":false,"message":"missing service name"}"#.into(),
            };
            if let Err(e) = runfs::write_service_command(cmd, name) {
                return format!(r#"{{"ok":false,"message":"write ctl cmd: {e}"}}"#);
            }
            format!(r#"{{"ok":true,"message":"{cmd} queued for {name}"}}"#)
        }

        "reboot" => {
            runfs::write_secure("reboot-after-apply", "control-socket");
            r#"{"ok":true,"message":"reboot queued"}"#.into()
        }

        "shutdown" => {
            runfs::write_secure("shutdown-requested", "control-socket");
            r#"{"ok":true,"message":"shutdown queued"}"#.into()
        }

        "poweroff" => {
            runfs::write_secure("poweroff-requested", "control-socket");
            r#"{"ok":true,"message":"poweroff queued"}"#.into()
        }

        _ => format!(r#"{{"ok":false,"message":"unknown command: {cmd}"}}"#),
    }
}
