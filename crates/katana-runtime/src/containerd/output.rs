use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use nix::sys::stat::Mode;
use tokio::fs::{File, OpenOptions};
use tokio::io::{self as async_io, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::net::unix::pipe::{OpenOptions as PipeOptions, Receiver, Sender};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::warn;
use uuid::Uuid;

const WORKLOAD_IO_DIR: &str = "/run/katana/workload-io";
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 32 * 1024;

pub(crate) struct TaskOutput {
    dir: PathBuf,
    log: PathBuf,
}

impl TaskOutput {
    pub(crate) fn for_workload(id: Uuid, log_dir: &Path) -> Self {
        Self {
            dir: Path::new(WORKLOAD_IO_DIR).join(id.to_string()),
            log: log_dir.join(format!("{id}.log")),
        }
    }

    pub(crate) fn log_path(&self) -> &Path {
        &self.log
    }

    pub(crate) fn stdout(&self) -> PathBuf {
        self.dir.join("stdout")
    }

    pub(crate) fn stderr(&self) -> PathBuf {
        self.dir.join("stderr")
    }

    pub(crate) async fn prepare(&self) -> io::Result<([Sender; 2], OutputDrains)> {
        tokio::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .await?;
        let mut open = PipeOptions::new();
        open.read_write(true);
        let stdout = self.stdout();
        let stderr = self.stderr();
        for path in [&stdout, &stderr] {
            nix::unistd::mkfifo(path, Mode::S_IRUSR | Mode::S_IWUSR).map_err(io::Error::from)?;
        }

        // Hold writers open until the shim connects and Start returns.
        let keepers = [open.open_sender(&stdout)?, open.open_sender(&stderr)?];
        Ok((keepers, self.attach().await?))
    }

    pub(crate) async fn attach(&self) -> io::Result<OutputDrains> {
        let open = PipeOptions::new();
        let stdout = open.open_receiver(self.stdout())?;
        let stderr = open.open_receiver(self.stderr())?;
        // Disk pressure must never prevent the readers from draining the FIFOs.
        let (tx, rx) = mpsc::channel(32);
        Ok(OutputDrains([
            spawn_drain(stdout, tx.clone(), "stdout"),
            spawn_drain(stderr, tx, "stderr"),
            tokio::spawn(write_log(self.log.clone(), rx)),
        ]))
    }

    pub(crate) async fn remove_fifos(&self) -> io::Result<()> {
        match tokio::fs::remove_dir_all(&self.dir).await {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub(crate) async fn remove_log(&self) -> io::Result<()> {
        match tokio::fs::remove_file(&self.log).await {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

pub(crate) struct OutputDrains([JoinHandle<()>; 3]);

impl OutputDrains {
    pub(crate) async fn finish(mut self) {
        // Allow time to drain buffered data after the shim is removed.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        for task in &mut self.0 {
            if tokio::time::timeout_at(deadline, &mut *task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
    }
}

impl Drop for OutputDrains {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

struct WorkloadLog {
    path: PathBuf,
    file: File,
    bytes: u64,
}

impl WorkloadLog {
    async fn open(path: PathBuf) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            tokio::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .await?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .await?;
        let bytes = file.metadata().await?.len();
        let mut log = Self { path, file, bytes };
        if bytes > MAX_LOG_BYTES {
            log.rotate(&[]).await?;
        } else if (1..MAX_LOG_BYTES).contains(&bytes) {
            // Older releases wrote raw chunks. Start new records on a new line.
            log.file.seek(SeekFrom::End(-1)).await?;
            if log.file.read_u8().await? != b'\n' {
                log.append(b"\n").await?;
            }
        }
        Ok(log)
    }

    async fn append(&mut self, batch: &[u8]) -> io::Result<()> {
        if self.bytes + batch.len() as u64 > MAX_LOG_BYTES {
            return self.rotate(batch).await;
        }
        self.file.write_all(batch).await?;
        self.file.flush().await?;
        self.bytes += batch.len() as u64;
        Ok(())
    }

    async fn rotate(&mut self, batch: &[u8]) -> io::Result<()> {
        let parent = self.path.parent().map(Path::to_owned).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "workload log must have a parent",
            )
        })?;
        let temp = tokio::task::spawn_blocking(move || tempfile::NamedTempFile::new_in(parent))
            .await
            .map_err(io::Error::other)??;
        let (file, path) = temp.into_parts();
        let mut file = File::from_std(file);
        file.write_all(batch).await?;
        file.flush().await?;
        // Publish a new inode so followers can detect rotation even if the
        // replacement grows past their previous offset between polls.
        path.persist(&self.path).map_err(|error| error.error)?;
        self.file = file;
        self.bytes = batch.len() as u64;
        Ok(())
    }
}

async fn write_log(path: PathBuf, mut rx: mpsc::Receiver<Vec<u8>>) {
    let result: io::Result<()> = async {
        if let Some(batch) = rx.recv().await {
            let mut log = WorkloadLog::open(path.clone()).await?;
            log.append(&batch).await?;
            while let Some(batch) = rx.recv().await {
                log.append(&batch).await?;
            }
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        warn!(path = %path.display(), %error, "discarding workload output after log write failed");
    }
}

fn append_record(batch: &mut Vec<u8>, stream: &str, line: &[u8]) {
    let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    batch.extend_from_slice(timestamp.as_bytes());
    batch.push(b' ');
    batch.extend_from_slice(stream.as_bytes());
    batch.push(b' ');
    batch.extend_from_slice(String::from_utf8_lossy(line).as_bytes());
    batch.push(b'\n');
}

fn spawn_drain(pipe: Receiver, tx: mpsc::Sender<Vec<u8>>, stream: &'static str) -> JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(error) = drain(pipe, tx, stream).await {
            warn!(stream, %error, "workload FIFO read failed");
        }
    })
}

async fn drain(
    mut pipe: Receiver,
    tx: mpsc::Sender<Vec<u8>>,
    stream: &'static str,
) -> io::Result<()> {
    let mut buffer = [0; 8192];
    let mut line = Vec::new();
    let mut warned = false;
    loop {
        let count = pipe.read(&mut buffer).await?;
        let mut batch = Vec::new();
        for &byte in &buffer[..count] {
            if byte == b'\n' {
                append_record(
                    &mut batch,
                    stream,
                    line.strip_suffix(b"\r").unwrap_or(&line),
                );
                line.clear();
            } else {
                if line.len() == MAX_LINE_BYTES {
                    append_record(&mut batch, stream, &line);
                    line.clear();
                }
                line.push(byte);
            }
        }
        if count == 0 && !line.is_empty() {
            append_record(&mut batch, stream, &line);
        }
        if !batch.is_empty() {
            match tx.try_send(batch) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    if !warned {
                        warn!(
                            stream,
                            "discarding workload output because the log queue is full"
                        );
                        warned = true;
                    }
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    async_io::copy(&mut pipe, &mut async_io::sink()).await?;
                    return Ok(());
                }
            }
        }
        if count == 0 {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests;
