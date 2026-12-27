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
//! install <disk>     → {"ok":true,"message":"..."}
//! ```
//!
//! Service lifecycle mutations are delivered directly to the reconciler over a
//! typed channel. `list` remains a read-only status snapshot operation.

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tracing::{info, warn};

const SOCK_PATH: &str = "/run/katana/init.sock";
const STATUS_FILE: &str = "/run/katana/service-status.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceControlCommand {
    Restart(String),
    Stop(String),
    Start(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostControlCommand {
    Reboot,
    Shutdown,
    Poweroff,
    Install { disk: String },
}

/// Spawn the control socket listener in a background task.
pub fn spawn(
    service_control_tx: mpsc::Sender<ServiceControlCommand>,
    host_control_tx: mpsc::Sender<HostControlCommand>,
) {
    tokio::spawn(async move {
        if let Err(e) = run(service_control_tx, host_control_tx).await {
            warn!(error = %e, "init control socket exited");
        }
    });
}

async fn run(
    service_control_tx: mpsc::Sender<ServiceControlCommand>,
    host_control_tx: mpsc::Sender<HostControlCommand>,
) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(SOCK_PATH);
    std::fs::create_dir_all("/run/katana")?;
    let listener = UnixListener::bind(SOCK_PATH)?;
    info!(path = SOCK_PATH, "init control socket listening");

    loop {
        let (stream, _) = listener.accept().await?;
        let service_control_tx = service_control_tx.clone();
        let host_control_tx = host_control_tx.clone();

        tokio::spawn(async move {
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();

            if let Ok(Some(line)) = lines.next_line().await {
                let response =
                    handle_command(line.trim(), &service_control_tx, &host_control_tx).await;
                let _ = writer.write_all(response.as_bytes()).await;
            }
        });
    }
}

async fn handle_command(
    line: &str,
    service_control_tx: &mpsc::Sender<ServiceControlCommand>,
    host_control_tx: &mpsc::Sender<HostControlCommand>,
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
                _ => return r#"{"ok":false,"message":"unknown service command"}"#.into(),
            };
            if service_control_tx.send(command).await.is_err() {
                return r#"{"ok":false,"message":"service reconciler unavailable"}"#.into();
            }
            format!(r#"{{"ok":true,"message":"{cmd} queued for {name}"}}"#)
        }

        "reboot" => queue_host_command(host_control_tx, HostControlCommand::Reboot, "reboot").await,
        "shutdown" => {
            queue_host_command(host_control_tx, HostControlCommand::Shutdown, "shutdown").await
        }
        "poweroff" => {
            queue_host_command(host_control_tx, HostControlCommand::Poweroff, "poweroff").await
        }
        "install" => {
            let Some(disk) = arg.filter(|disk| !disk.is_empty()) else {
                return r#"{"ok":false,"message":"missing install disk"}"#.into();
            };
            queue_host_command(
                host_control_tx,
                HostControlCommand::Install {
                    disk: disk.to_string(),
                },
                "install",
            )
            .await
        }

        _ => format!(r#"{{"ok":false,"message":"unknown command: {cmd}"}}"#),
    }
}

async fn queue_host_command(
    tx: &mpsc::Sender<HostControlCommand>,
    command: HostControlCommand,
    name: &str,
) -> String {
    if tx.send(command).await.is_err() {
        return r#"{"ok":false,"message":"PID1 host controller unavailable"}"#.into();
    }
    format!(r#"{{"ok":true,"message":"{name} queued"}}"#)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn service_command_is_sent_to_typed_channel() {
        let (tx, mut rx) = mpsc::channel(1);
        let (host_tx, _host_rx) = mpsc::channel(1);

        let response = handle_command("restart katana-api", &tx, &host_tx).await;

        assert!(response.contains(r#""ok":true"#));
        assert_eq!(
            rx.recv().await,
            Some(ServiceControlCommand::Restart("katana-api".into()))
        );
    }

    #[tokio::test]
    async fn service_command_reports_closed_reconciler_channel() {
        let (tx, rx) = mpsc::channel(1);
        let (host_tx, _host_rx) = mpsc::channel(1);
        drop(rx);

        let response = handle_command("stop katana-api", &tx, &host_tx).await;

        assert_eq!(
            response,
            r#"{"ok":false,"message":"service reconciler unavailable"}"#
        );
    }

    #[tokio::test]
    async fn install_command_is_sent_to_typed_host_channel() {
        let (service_tx, _service_rx) = mpsc::channel(1);
        let (host_tx, mut host_rx) = mpsc::channel(1);

        let response = handle_command("install /dev/sda", &service_tx, &host_tx).await;

        assert!(response.contains(r#""ok":true"#));
        assert_eq!(
            host_rx.recv().await,
            Some(HostControlCommand::Install {
                disk: "/dev/sda".into()
            })
        );
    }
}
