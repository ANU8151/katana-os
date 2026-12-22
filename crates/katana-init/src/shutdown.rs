use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc::Sender;
use tracing::{info, warn};

use crate::control::HostControlCommand;

/// Register before bootstrapping services so a kernel poweroff request can
/// be queued even before the machine control socket is available.
pub fn spawn_signal_handler(host_control_tx: Sender<HostControlCommand>) -> anyhow::Result<()> {
    let mut sigterm =
        signal(SignalKind::terminate()).map_err(|e| anyhow::anyhow!("SIGTERM handler: {e}"))?;
    tokio::spawn(async move {
        tokio::select! {
            Some(()) = sigterm.recv() => {
                info!("received SIGTERM — queued graceful power-off");
                let _ = host_control_tx.send(HostControlCommand::Poweroff).await;
            }
            _ = host_control_tx.closed() => {}
        }
    });
    Ok(())
}

/// The kernel runs /sbin/poweroff for a Hyper-V Shutdown IC request. Signal
/// our PID1 directly, including during early boot before init.sock exists.
/// Check the executable identity so invoking the applet on a development
/// host cannot signal an unrelated init process.
pub fn signal_machine_poweroff() -> anyhow::Result<bool> {
    let own = std::fs::metadata("/proc/self/exe")?;
    let init = std::fs::metadata("/proc/1/exe")?;
    if own.dev() != init.dev() || own.ino() != init.ino() {
        return Ok(false);
    }
    signal_poweroff(Pid::from_raw(1))?;
    Ok(true)
}

fn signal_poweroff(pid: Pid) -> nix::Result<()> {
    kill(pid, Signal::SIGTERM)
}

fn disable_cad(path: &Path) -> std::io::Result<()> {
    std::fs::write(path, b"0\n")
}

/// Disable hard CAD early, and consume/log the soft CAD SIGINT notifications.
pub fn setup_ctrl_alt_delete() -> anyhow::Result<()> {
    let mut sigint = signal(SignalKind::interrupt())?;
    tokio::spawn(async move {
        while sigint.recv().await.is_some() {
            info!("Ctrl+Alt+Delete (SIGINT) ignored");
        }
    });
    disable_cad(Path::new("/proc/sys/kernel/ctrl-alt-del"))?;
    info!("kernel Ctrl+Alt+Delete reboot disabled");
    Ok(())
}

/// Keep containerd, storage and networking alive until the API acknowledges
/// that all workload tasks and volumes have been drained.
pub async fn drain_workloads() -> anyhow::Result<()> {
    let policy = katana_common::machine_config::load_canonical_machine_config_or_default()
        .map(|loaded| loaded.config.machine.runtime)
        .unwrap_or_default();
    let grace = Duration::from_secs(u64::from(policy.shutdown_grace_seconds));
    let result = tokio::time::timeout(
        grace + Duration::from_secs(90),
        request_drain(Path::new(katana_common::WORKLOAD_DRAIN_SOCKET)),
    )
    .await;
    match result {
        Ok(result) => result,
        Err(error) => {
            warn!(%error, "workload drain acknowledgement timed out");
            Err(error.into())
        }
    }
}

async fn request_drain(path: &Path) -> anyhow::Result<()> {
    let mut stream = tokio::net::UnixStream::connect(path).await?;
    stream.write_all(b"drain\n").await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    if response.trim() != "ok" {
        anyhow::bail!("workload drain failed: {}", response.trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
