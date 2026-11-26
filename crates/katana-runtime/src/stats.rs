use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Default)]
pub struct WorkloadStats {
    pub cpu_usec: u64,
    pub memory_current: u64,
    pub memory_limit: u64,
    pub disk_read: u64,
    pub disk_write: u64,
    pub net_rx: u64,
    pub net_tx: u64,
}

pub fn cpu_percent(previous: u64, current: u64, elapsed: Duration) -> f32 {
    if elapsed.is_zero() {
        return 0.0;
    }
    (current.saturating_sub(previous) as f64 / elapsed.as_secs_f64() / 10_000.0) as f32
}

pub(crate) fn read(
    pid: u32,
    expected: &Path,
    workload_id: &str,
    memory_mb: u32,
    interface: &Path,
) -> io::Result<WorkloadStats> {
    let process = Path::new("/proc").join(pid.to_string());
    let proc_cgroup = fs::read_to_string(process.join("cgroup")).unwrap_or_default();
    let active = unified_path(Path::new("/sys/fs/cgroup"), &proc_cgroup);
    let cgroup = match active.as_deref() {
        Some(active) if active.starts_with(expected) => expected,
        _ if populated(expected) => expected,
        Some(active)
            if active
                .iter()
                .any(|part| part.to_string_lossy().contains(workload_id)) =>
        {
            active
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("active workload cgroup not found (task PID {pid})"),
            ))
        }
    };

    let mut stats = read_cgroup(cgroup, u64::from(memory_mb) * 1024 * 1024)?;
    if interface.exists() {
        // A guest transmit is received by the host side of the veth, and vice versa.
        let counters = interface.join("statistics");
        stats.net_rx = read_counter(counters.join("tx_bytes"))?;
        stats.net_tx = read_counter(counters.join("rx_bytes"))?;
    }
    Ok(stats)
}

fn unified_path(root: &Path, contents: &str) -> Option<PathBuf> {
    let path = contents
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))?;
    let path = Path::new(path);
    if path.as_os_str().is_empty()
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return None;
    }
    Some(root.join(path))
}

fn populated(path: &Path) -> bool {
    fs::read_to_string(path.join("cgroup.events"))
        .is_ok_and(|events| events.lines().any(|line| line == "populated 1"))
}

fn read_cgroup(path: &Path, configured_limit: u64) -> io::Result<WorkloadStats> {
    let memory_current = read_counter(path.join("memory.current"))?;
    let memory_limit = match read_counter(path.join("memory.max")) {
        Ok(limit) => limit,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            configured_limit
        }
        Err(error) => return Err(error),
    };
    let cpu = fs::read_to_string(path.join("cpu.stat"))?;
    let cpu_usec = cpu
        .lines()
        .find_map(|line| line.strip_prefix("usage_usec ")?.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "cpu.stat missing usage_usec"))?;
    let io = fs::read_to_string(path.join("io.stat"))?;
    let (disk_read, disk_write) = disk_counters(&io);
    Ok(WorkloadStats {
        cpu_usec,
        memory_current,
        memory_limit,
        disk_read,
        disk_write,
        ..Default::default()
    })
}

fn read_counter(path: PathBuf) -> io::Result<u64> {
    fs::read_to_string(&path)?.trim().parse().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {error}", path.display()),
        )
    })
}

fn disk_counters(contents: &str) -> (u64, u64) {
    let total = |key| {
        contents
            .split_whitespace()
            .filter_map(|field| field.strip_prefix(key)?.parse::<u64>().ok())
            .fold(0, u64::saturating_add)
    };
    (total("rbytes="), total("wbytes="))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_v2_path_and_reads_live_stats_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("katana/demo/web");
        fs::create_dir_all(&path).unwrap();
        for (file, content) in [
            ("memory.current", "67108864\n"),
            ("memory.max", "max\n"),
            ("cpu.stat", "usage_usec 500000\nuser_usec 350000\n"),
            (
                "io.stat",
                "8:1 rbytes=100 wbytes=200 rios=5\n8:2 rbytes=25 wbytes=45\n",
            ),
        ] {
            fs::write(path.join(file), content).unwrap();
        }
        assert_eq!(
            unified_path(dir.path(), "0::/katana/demo/web\n"),
            Some(path.clone())
        );
        assert_eq!(unified_path(dir.path(), "0::/../../\n"), None);
        let stats = read_cgroup(&path, 128 * 1024 * 1024).unwrap();
        assert_eq!(stats.memory_current, 64 * 1024 * 1024);
        assert_eq!(stats.memory_limit, 128 * 1024 * 1024);
        assert_eq!(stats.cpu_usec, 500000);
        assert_eq!((stats.disk_read, stats.disk_write), (125, 245));
        assert_eq!(
            cpu_percent(250000, stats.cpu_usec, Duration::from_secs(1)),
            25.0
        );
        fs::write(path.join("memory.max"), "33554432\n").unwrap();
        assert_eq!(read_cgroup(&path, 0).unwrap().memory_limit, 33554432);
    }
}
