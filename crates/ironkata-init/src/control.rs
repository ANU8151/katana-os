//! Unix socket control interface for ironkata-init.
//!
//! Listens on `/run/ironkata/init.sock` and accepts line-based commands:
//!
//! ```text
//! list               → JSON array of ServiceEntry objects
//! start <name>       → {"ok":true,"message":"..."}
//! stop <name>        → {"ok":true,"message":"..."}
//! restart <name>     → {"ok":true,"message":"..."}
//! ```
//!
//! Communication with the ServiceManager supervision loop uses the filesystem:
//! - `list` reads `/run/ironkata/service-status.json` (written on every state change)
//! - `start`/`stop`/`restart` write `/run/ironkata/service-ctl/<cmd>/<service>` (polled each tick)

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tracing::{info, warn};

const SOCK_PATH: &str = "/run/ironkata/init.sock";
const STATUS_FILE: &str = "/run/ironkata/service-status.json";
const CTL_DIR: &str = "/run/ironkata/service-ctl";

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
    std::fs::create_dir_all("/run/ironkata")?;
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
        "list" => {
            std::fs::read_to_string(STATUS_FILE).unwrap_or_else(|_| "[]".into())
        }

        "restart" | "stop" | "start" => {
            let name = match arg {
                Some(n) if !n.is_empty() => n,
                _ => return r#"{"ok":false,"message":"missing service name"}"#.into(),
            };
            let cmd_dir = format!("{CTL_DIR}/{cmd}");
            if let Err(e) = std::fs::create_dir_all(&cmd_dir) {
                return format!(r#"{{"ok":false,"message":"create ctl dir: {e}"}}"#);
            }
            let cmd_file = format!("{cmd_dir}/{name}");
            if let Err(e) = std::fs::write(&cmd_file, "") {
                return format!(r#"{{"ok":false,"message":"write ctl cmd: {e}"}}"#);
            }
            format!(r#"{{"ok":true,"message":"{cmd} queued for {name}"}}"#)
        }

        _ => format!(r#"{{"ok":false,"message":"unknown command: {cmd}"}}"#),
    }
}
