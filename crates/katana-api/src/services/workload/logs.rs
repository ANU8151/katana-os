use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use chrono::DateTime;
use katana_proto::workload::{WorkloadLogEntry, WorkloadLogsRequest};
use katana_runtime::runtime::WorkloadSummary;
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, BufReader, SeekFrom};
use tokio::sync::watch;
use tokio_stream::Stream;
use tonic::Status;

const DEFAULT_TAIL: u32 = 100;
const FOLLOW_INTERVAL: Duration = Duration::from_millis(200);
// New records are at most 32 KiB of raw output, plus UTF-8 replacement and
// headers. Bound reads of legacy unstructured logs as well.
const MAX_RECORD_BYTES: usize = 128 * 1024;

pub(super) type LogStream = Pin<Box<dyn Stream<Item = Result<WorkloadLogEntry, Status>> + Send>>;

pub(super) fn resolve_target<'a>(
    workloads: &'a [WorkloadSummary],
    tenant: &str,
    tenant_id: &str,
    target: &str,
) -> Result<&'a str, Box<Status>> {
    let scoped = workloads
        .iter()
        .filter(|workload| workload.tenant == tenant || workload.tenant == tenant_id);
    if let Some(workload) = scoped.clone().find(|workload| workload.vm_id == target) {
        return Ok(&workload.vm_id);
    }
    let mut matches = scoped.filter(|workload| workload.workload_name == target);
    match (matches.next(), matches.next()) {
        (Some(workload), None) => Ok(&workload.vm_id),
        (None, _) => Err(Status::not_found(format!(
            "workload '{target}' not found in tenant '{tenant}'"
        ))
        .into()),
        (Some(_), Some(_)) => Err(Status::invalid_argument(format!(
            "workload name '{target}' is ambiguous in tenant '{tenant}'; use a workload ID"
        ))
        .into()),
    }
}

pub(super) fn stream(
    path: PathBuf,
    mut deleted: watch::Receiver<bool>,
    request: WorkloadLogsRequest,
) -> LogStream {
    Box::pin(async_stream::try_stream! {
        let log_error = |error| Status::internal(format!("cannot read workload log: {error}"));
        let mut cursor = LogCursor::open(&path).await.map_err(log_error)?;
        if let Some(cursor) = cursor.as_mut() {
            cursor.seek_tail(request.tail.unwrap_or(DEFAULT_TAIL), request.follow).await.map_err(log_error)?;
        }
        let mut replacement = None;

        loop {
            if *deleted.borrow() {
                break;
            }
            if let Some(current) = cursor.as_mut() {
                if let Some(line) = current.next_record().await.map_err(log_error)? {
                    yield parse_record(line, request.timestamps);
                    continue;
                }
            }
            if let Some(next) = replacement.take() {
                cursor = Some(next);
                continue;
            }
            if !request.follow {
                break;
            }

            tokio::select! {
                _ = deleted.changed() => break,
                _ = tokio::time::sleep(FOLLOW_INTERVAL) => {}
            }
            replacement = LogCursor::open(&path)
                .await
                .map_err(log_error)?
                .filter(|next| cursor.as_ref().is_none_or(|current| current.identity != next.identity));
            // On rotation, drain any final bytes of the old inode before
            // starting at the beginning of the replacement.
        }
    })
}

struct LogCursor {
    reader: BufReader<File>,
    identity: (u64, u64),
    len: u64,
    remaining: Option<u64>,
    pending: Vec<u8>,
}

impl LogCursor {
    async fn open(path: &Path) -> io::Result<Option<Self>> {
        let file = match File::open(path).await {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata().await?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "workload log is not a file",
            ));
        }
        Ok(Some(Self {
            reader: BufReader::new(file),
            identity: (metadata.dev(), metadata.ino()),
            len: metadata.len(),
            remaining: None,
            pending: Vec::new(),
        }))
    }

    async fn seek_tail(&mut self, tail: u32, follow: bool) -> io::Result<()> {
        let start = tail_offset(self.reader.get_mut(), self.len, tail).await?;
        self.reader.seek(SeekFrom::Start(start)).await?;
        self.remaining = (!follow).then_some(self.len - start);
        Ok(())
    }

    async fn next_record(&mut self) -> io::Result<Option<String>> {
        let limit = (MAX_RECORD_BYTES - self.pending.len()) as u64;
        let limit = limit.min(self.remaining.unwrap_or(u64::MAX));
        let read = (&mut self.reader)
            .take(limit)
            .read_until(b'\n', &mut self.pending)
            .await?;
        if let Some(remaining) = self.remaining.as_mut() {
            *remaining -= read as u64;
        }
        if self.pending.is_empty() {
            return Ok(None);
        }
        if self.pending.last() == Some(&b'\n') {
            self.pending.pop();
            if self.pending.last() == Some(&b'\r') {
                self.pending.pop();
            }
        } else if self.pending.len() < MAX_RECORD_BYTES && self.remaining.is_none() {
            // Keep an incomplete line until more bytes arrive.
            return Ok(None);
        }
        let line = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        Ok(Some(line))
    }
}

async fn tail_offset(file: &mut File, len: u64, mut tail: u32) -> io::Result<u64> {
    if tail == 0 {
        return Ok(len);
    }
    let mut end = len;
    let mut buffer = [0; 8192];
    while end > 0 {
        let start = end.saturating_sub(buffer.len() as u64);
        let chunk = &mut buffer[..(end - start) as usize];
        file.seek(SeekFrom::Start(start)).await?;
        file.read_exact(chunk).await?;
        for (index, &byte) in chunk.iter().enumerate().rev() {
            let position = start + index as u64;
            if byte == b'\n' && position != len - 1 {
                tail -= 1;
                if tail == 0 {
                    return Ok(position + 1);
                }
            }
        }
        end = start;
    }
    Ok(0)
}

fn parse_record(line: String, timestamps: bool) -> WorkloadLogEntry {
    if let Some((timestamp, rest)) = line.split_once(' ') {
        if let Some((stream, message)) = rest.split_once(' ') {
            if matches!(stream, "stdout" | "stderr")
                && DateTime::parse_from_rfc3339(timestamp).is_ok()
            {
                return WorkloadLogEntry {
                    timestamp: if timestamps {
                        timestamp.to_owned()
                    } else {
                        String::new()
                    },
                    stream: stream.to_owned(),
                    message: message.to_owned(),
                };
            }
        }
    }
    WorkloadLogEntry {
        message: line,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests;
