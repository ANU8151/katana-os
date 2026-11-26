use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use katana_common::service_logs::ServiceLogLine;
use katana_proto::machine::{LogEvent, LogLevel};

const READ_BLOCK: u64 = 64 * 1024;

#[derive(Default)]
pub struct ServiceLogs {
    offsets: HashMap<(u64, u64), u64>,
}

impl ServiceLogs {
    /// Read the newest entries across services, then continue from the same
    /// file offsets. Inode tracking keeps rotation from replaying old lines.
    pub fn read(
        &mut self,
        dirs: &[&str],
        filter: &str,
        tail: Option<usize>,
    ) -> io::Result<Vec<LogEvent>> {
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        for dir in dirs {
            let entries = match fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let Some(service) = service_name(&path, filter) else {
                    continue;
                };
                if !entry.file_type()?.is_file() {
                    continue;
                }
                let file = match File::open(&path) {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                let meta = file.metadata()?;
                let id = (meta.dev(), meta.ino());
                if !seen.insert(id) {
                    continue;
                }
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |duration| duration.as_nanos() as u64);
                files.push((
                    mtime,
                    path.clone(),
                    service.to_owned(),
                    id,
                    meta.len(),
                    file,
                ));
            }
        }
        files.sort_unstable_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));

        let mut events = Vec::new();
        for (mtime, _, service, id, len, mut file) in files {
            let (start, skip_partial) = if let Some(tail) = tail {
                tail_offset(&mut file, len, tail)?
            } else {
                (
                    self.offsets
                        .get(&id)
                        .copied()
                        .filter(|offset| *offset <= len)
                        .unwrap_or(0),
                    false,
                )
            };
            file.seek(SeekFrom::Start(start))?;
            let mut bytes = Vec::new();
            file.take(len - start).read_to_end(&mut bytes)?;
            let end = bytes
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |pos| pos + 1);
            self.offsets.insert(id, start + end as u64);
            let first = if skip_partial {
                bytes[..end]
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map_or(end, |pos| pos + 1)
            } else {
                0
            };
            let text = String::from_utf8_lossy(&bytes[first..end]);
            let mut entries: Vec<_> = text
                .lines()
                .rev()
                .take(tail.unwrap_or(usize::MAX))
                .map(|line| event(&service, mtime, line))
                .collect();
            entries.reverse();
            events.extend(entries);
        }
        self.offsets.retain(|id, _| seen.contains(id));
        events.sort_by_key(|event| event.timestamp_ns);
        if let Some(tail) = tail {
            events.drain(..events.len().saturating_sub(tail));
        }
        Ok(events)
    }
}

fn service_name<'a>(path: &'a Path, filter: &str) -> Option<&'a str> {
    let (name, suffix) = path.file_name()?.to_str()?.split_once(".log")?;
    let is_log = matches!(suffix, "" | ".1" | ".2" | ".3");
    let selected =
        filter.is_empty() || name == filter || name.strip_prefix("katana-") == Some(filter);
    (is_log && !name.is_empty() && selected).then_some(name)
}

fn tail_offset(file: &mut File, len: u64, tail: usize) -> io::Result<(u64, bool)> {
    let mut start = len;
    let mut lines = 0;
    let mut block = vec![0; READ_BLOCK as usize];
    while start > 0 && lines <= tail {
        let count = start.min(READ_BLOCK);
        start -= count;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut block[..count as usize])?;
        lines += block[..count as usize]
            .iter()
            .filter(|byte| **byte == b'\n')
            .count();
    }
    Ok((start, start > 0))
}

fn event(service: &str, mtime: u64, line: &str) -> LogEvent {
    let entry: ServiceLogLine = serde_json::from_str(line).unwrap_or_else(|_| ServiceLogLine {
        timestamp_ns: mtime,
        level: String::new(),
        message: line.to_owned(),
    });
    let level = match entry.level.as_str() {
        "error" => LogLevel::Error,
        "warn" => LogLevel::Warn,
        "debug" => LogLevel::Debug,
        _ => LogLevel::Info,
    };
    LogEvent {
        service: service.to_owned(),
        level: level as i32,
        message: entry.message,
        timestamp_ns: entry.timestamp_ns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn append(path: &Path, message: &str, timestamp_ns: u64) {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(
            file,
            "{}",
            serde_json::json!({
                "message": message, "timestamp_ns": timestamp_ns, "level": "warn"
            })
        )
        .unwrap();
    }

    #[test]
    fn filters_and_tails_globally_and_follows_through_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = [dir.path().to_str().unwrap()];
        let api = dir.path().join("katana-api.log");
        let containerd = dir.path().join("containerd.log");
        append(&api, "old", 1);
        append(&containerd, "container", 2);
        append(&api, "ready", 3);

        let mut reader = ServiceLogs::default();
        let events = reader.read(&dirs, "", Some(2)).unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| event.message.as_str())
                .collect::<Vec<_>>(),
            ["container", "ready"]
        );
        let filtered = reader.read(&dirs, "api", Some(1)).unwrap();
        assert_eq!(filtered[0].service, "katana-api");
        assert_eq!(filtered[0].level, LogLevel::Warn as i32);
        assert!(reader.read(&dirs, "../api", Some(1)).unwrap().is_empty());

        reader.read(&dirs, "api", Some(10)).unwrap();
        append(&api, "before rotate", 4);
        fs::rename(&api, dir.path().join("katana-api.log.1")).unwrap();
        append(&api, "after rotate", 5);
        let events = reader.read(&dirs, "api", None).unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| event.message.as_str())
                .collect::<Vec<_>>(),
            ["before rotate", "after rotate"]
        );
        assert!(reader.read(&dirs, "api", None).unwrap().is_empty());
    }
}
