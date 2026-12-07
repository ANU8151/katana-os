use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nix::sys::stat::Mode;
use tokio::fs::{File, OpenOptions};
use tokio::io::{self as async_io, AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe::{OpenOptions as PipeOptions, Receiver, Sender};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::warn;
use uuid::Uuid;

const WORKLOAD_IO_DIR: &str = "/run/katana/workload-io";
const WORKLOAD_LOG_DIR: &str = "/var/log/katana/workloads";
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

pub(crate) struct TaskOutput {
    dir: PathBuf,
    log: PathBuf,
}

impl TaskOutput {
    pub(crate) fn for_workload(id: Uuid) -> Self {
        Self {
            dir: Path::new(WORKLOAD_IO_DIR).join(id.to_string()),
            log: Path::new(WORKLOAD_LOG_DIR).join(format!("{id}.log")),
        }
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

        // Open read-write before Create so the shim can connect its writers
        // without blocking. The separate read-only drain descriptors can see
        // real EOF once Start returns and the keepers have been dropped.
        let keepers = [open.open_sender(&stdout)?, open.open_sender(&stderr)?];
        Ok((keepers, self.attach().await?))
    }

    pub(crate) async fn attach(&self) -> io::Result<OutputDrains> {
        let open = PipeOptions::new();
        let stdout = open.open_receiver(self.stdout())?;
        let stderr = open.open_receiver(self.stderr())?;
        let log = match WorkloadLog::open(&self.log).await {
            Ok(log) => Some(log),
            Err(error) => {
                warn!(path = %self.log.display(), %error, "discarding workload output");
                None
            }
        };
        let log = Arc::new(Mutex::new(log));
        Ok(OutputDrains([
            tokio::spawn(drain(stdout, Arc::clone(&log), "stdout")),
            tokio::spawn(drain(stderr, log, "stderr")),
        ]))
    }

    pub(crate) async fn remove(&self) -> io::Result<()> {
        match tokio::fs::remove_dir_all(&self.dir).await {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

pub(crate) struct OutputDrains([JoinHandle<io::Result<()>>; 2]);

impl OutputDrains {
    pub(crate) async fn finish(mut self) {
        // The shim has been removed. Let the drains consume buffered data
        // before relinquishing the FIFO paths, with a bound for a stray writer.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            for task in &mut self.0 {
                let _ = task.await;
            }
        })
        .await;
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
    file: File,
    bytes: u64,
}

impl WorkloadLog {
    async fn open(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
            .await?;
        let mut bytes = file.metadata().await?.len();
        if bytes > MAX_LOG_BYTES {
            file.set_len(0).await?;
            bytes = 0;
        }
        Ok(Self { file, bytes })
    }

    async fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.bytes + bytes.len() as u64 > MAX_LOG_BYTES {
            self.file.set_len(0).await?;
            self.bytes = 0;
        }
        self.file.write_all(bytes).await?;
        self.file.flush().await?;
        self.bytes += bytes.len() as u64;
        Ok(())
    }
}

async fn drain(
    mut pipe: Receiver,
    log: Arc<Mutex<Option<WorkloadLog>>>,
    stream: &'static str,
) -> io::Result<()> {
    let mut buffer = [0; 8192];
    loop {
        let count = pipe.read(&mut buffer).await?;
        if count == 0 {
            return Ok(());
        }

        {
            let mut writer = log.lock().await;
            if let Some(file) = writer.as_mut() {
                match file.append(&buffer[..count]).await {
                    Ok(()) => continue,
                    Err(error) => {
                        warn!(stream, %error, "discarding workload output after log write failed");
                        *writer = None;
                    }
                }
            }
        }
        async_io::copy(&mut pipe, &mut async_io::sink()).await?;
        return Ok(());
    }
}

#[cfg(test)]
mod tests;
