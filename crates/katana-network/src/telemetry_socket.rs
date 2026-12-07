use std::path::Path;

use tokio::{
    io::AsyncWriteExt,
    net::{UnixListener, UnixStream},
};
use tracing::{debug, info, warn};

use crate::flight_recorder::{FlightRecorder, SNAPSHOT_SOCKET_PATH};

pub async fn run(recorder: FlightRecorder) {
    if let Err(error) = run_inner(recorder).await {
        warn!(%error, "flight recorder snapshot socket stopped");
    }
}

async fn run_inner(recorder: FlightRecorder) -> anyhow::Result<()> {
    let path = Path::new(SNAPSHOT_SOCKET_PATH);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    if path.exists() {
        tokio::fs::remove_file(path).await?;
    }

    let listener = UnixListener::bind(path)?;
    info!(
        path = SNAPSHOT_SOCKET_PATH,
        "flight recorder snapshot socket listening"
    );

    loop {
        let (stream, _) = listener.accept().await?;
        let recorder = recorder.clone();
        tokio::spawn(async move {
            if let Err(error) = write_snapshot(stream, recorder).await {
                debug!(%error, "failed to serve flight recorder snapshot");
            }
        });
    }
}

async fn write_snapshot(mut stream: UnixStream, recorder: FlightRecorder) -> anyhow::Result<()> {
    let snapshot = recorder.snapshot();
    let payload = serde_json::to_vec(&snapshot)?;
    stream.write_all(&payload).await?;
    stream.write_all(b"\n").await?;
    stream.shutdown().await?;
    Ok(())
}
