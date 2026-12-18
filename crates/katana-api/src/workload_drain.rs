use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use katana_common::WORKLOAD_DRAIN_SOCKET;
use katana_runtime::RuntimeManager;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tracing::{info, warn};

/// Local-only control path for PID 1. API service restarts use SIGTERM and
/// leave running workloads alone.
pub fn spawn(runtime: Arc<RuntimeManager>) {
    let path = std::env::var_os("KATANA_INTERNAL_SOCK")
        .map(|path| PathBuf::from(path).with_file_name("workload-drain.sock"))
        .unwrap_or_else(|| PathBuf::from(WORKLOAD_DRAIN_SOCKET));
    tokio::spawn(async move {
        if let Err(error) = run(&path, runtime).await {
            warn!(%error, "workload drain socket failed");
        }
    });
}

async fn run(path: &Path, runtime: Arc<RuntimeManager>) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    info!(path = %path.display(), "workload drain socket listening");
    loop {
        let (mut stream, _) = listener.accept().await?;
        if !stream
            .peer_cred()
            .is_ok_and(|credentials| credentials.uid() == 0)
        {
            continue;
        }
        let mut command = [0; 6];
        if !matches!(
            tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut command)).await,
            Ok(Ok(_))
        ) || command != *b"drain\n"
        {
            continue;
        }
        let policy = katana_common::machine_config::load_canonical_machine_config_or_default()
            .map(|loaded| loaded.config.machine.runtime)
            .unwrap_or_default();
        let grace = Duration::from_secs(u64::from(policy.shutdown_grace_seconds));
        let response = match runtime.drain(grace).await {
            Ok(()) => "ok\n".to_owned(),
            Err(error) => format!("error: {error}\n"),
        };
        if let Err(error) = stream.write_all(response.as_bytes()).await {
            warn!(%error, "could not acknowledge workload drain");
        }
    }
}
