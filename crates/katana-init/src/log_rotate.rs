//! Persist supervised process output where the MachineService can tail it.
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use katana_common::service_logs::{ServiceLogLine, SERVICE_LOG_DIRS};
use tokio::io::AsyncWriteExt;

const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;
const ROTATIONS: u32 = 3;

pub struct ServiceLog {
    name: &'static str,
}

impl ServiceLog {
    pub fn new(name: &'static str) -> Self {
        Self { name }
    }

    pub async fn append(&self, message: &str, level: &str) {
        let timestamp_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let entry = ServiceLogLine {
            timestamp_ns,
            level: level.to_owned(),
            message: message.to_owned(),
        };
        let Ok(mut bytes) = serde_json::to_string(&entry) else {
            return;
        };
        bytes.push('\n');
        for dir in SERVICE_LOG_DIRS {
            if self.write(Path::new(dir), bytes.as_bytes()).await.is_ok() {
                break;
            }
        }
    }

    async fn write(&self, dir: &Path, line: &[u8]) -> std::io::Result<()> {
        tokio::fs::create_dir_all(dir).await?;
        let path = dir.join(format!("{}.log", self.name));
        if tokio::fs::metadata(&path)
            .await
            .is_ok_and(|meta| meta.len() >= MAX_LOG_BYTES)
        {
            for n in (1..ROTATIONS).rev() {
                let _ = tokio::fs::rename(
                    path.with_extension(format!("log.{n}")),
                    path.with_extension(format!("log.{}", n + 1)),
                )
                .await;
            }
            tokio::fs::rename(&path, path.with_extension("log.1")).await?;
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
            .await?;
        file.write_all(line).await?;
        file.flush().await
    }
}
