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
//! Service lifecycle mutations are delivered directly to the reconciler over a
//! typed channel. `list` remains a read-only status snapshot operation.

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::runfs;

const SOCK_PATH: &str = "/run/katana/init.sock";
const STATUS_FILE: &str = "/run/katana/service-status.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceControlCommand {
    Restart(String),
    Stop(String),
    Start(String),
}

/// Spawn the control socket listener in a background task.
pub fn spawn(service_control_tx: mpsc::Sender<ServiceControlCommand>) {
    tokio::spawn(async move {
        if let Err(e) = run(service_control_tx).await {
            warn!(error = %e, "init control socket exited");
        }
    });
}

async fn run(service_control_tx: mpsc::Sender<ServiceControlCommand>) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(SOCK_PATH);
    std::fs::create_dir_all("/run/katana")?;
    let listener = UnixListener::bind(SOCK_PATH)?;
    info!(path = SOCK_PATH, "init control socket listening");

    loop {
        let (stream, _) = listener.accept().await?;
        let service_control_tx = service_control_tx.clone();

        tokio::spawn(async move {
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();

            if let Ok(Some(line)) = lines.next_line().await {
                let response = handle_command(line.trim(), &service_control_tx).await;
                let _ = writer.write_all(response.as_bytes()).await;
            }
        });
    }
}

async fn handle_command(
    line: &str,
    service_control_tx: &mpsc::Sender<ServiceControlCommand>,
) -> String {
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
            let command = match cmd {
                "restart" => ServiceControlCommand::Restart(name.to_string()),
                "stop" => ServiceControlCommand::Stop(name.to_string()),
                "start" => ServiceControlCommand::Start(name.to_string()),
                _ => unreachable!(),
            };
            if service_control_tx.send(command).await.is_err() {
                return r#"{"ok":false,"message":"service reconciler unavailable"}"#.into();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn service_command_is_sent_to_typed_channel() {
        let (tx, mut rx) = mpsc::channel(1);

        let response = handle_command("restart katana-api", &tx).await;

        assert!(response.contains(r#""ok":true"#));
        assert_eq!(
            rx.recv().await,
            Some(ServiceControlCommand::Restart("katana-api".into()))
        );
    }

    #[tokio::test]
    async fn service_command_reports_closed_reconciler_channel() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);

        let response = handle_command("stop katana-api", &tx).await;

        assert_eq!(
            response,
            r#"{"ok":false,"message":"service reconciler unavailable"}"#
        );
    }
}
