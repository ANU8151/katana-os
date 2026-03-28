use std::path::{Path, PathBuf};

use tracing::warn;

use crate::config::SchedulerConfig;
use crate::error::{Result, SchedulerError};

/// Typed wrapper for a cgroup v2 path.
#[derive(Debug, Clone)]
pub struct CgroupPath(PathBuf);

impl CgroupPath {
    /// The Katana cgroup root.
    pub fn root(cfg: &SchedulerConfig) -> Self {
        Self(cfg.cgroup_root.clone())
    }

    /// Tenant slice: /sys/fs/cgroup/katana/<tenant>
    pub fn tenant(cfg: &SchedulerConfig, tenant: &str) -> Self {
        Self(cfg.cgroup_root.join(tenant))
    }

    /// Workload leaf: /sys/fs/cgroup/katana/<tenant>/<workload>
    pub fn workload(cfg: &SchedulerConfig, tenant: &str, workload: &str) -> Self {
        Self(cfg.cgroup_root.join(tenant).join(workload))
    }

    /// Return the underlying path.
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Check whether this cgroup directory exists.
    pub fn exists(&self) -> bool {
        self.0.exists()
    }

    /// Create the cgroup directory hierarchy.
    pub fn create(&self) -> Result<()> {
        std::fs::create_dir_all(&self.0).map_err(|e| SchedulerError::CgroupCreate {
            path: self.0.clone(),
            reason: e.to_string(),
        })?;
        Ok(())
    }

    /// Delete the cgroup after moving all pids to the parent.
    pub fn delete(&self) -> Result<()> {
        if !self.0.exists() {
            return Ok(());
        }

        // Move all pids to parent cgroup.
        if let Some(parent) = self.0.parent() {
            if let Ok(pids) = self.read("cgroup.procs") {
                let parent_procs = parent.join("cgroup.procs");
                for line in pids.lines() {
                    let pid = line.trim();
                    if !pid.is_empty() {
                        let _ = std::fs::write(&parent_procs, pid);
                    }
                }
            }
        }

        std::fs::remove_dir(&self.0).map_err(|e| SchedulerError::CgroupDelete {
            path: self.0.clone(),
            reason: e.to_string(),
        })
    }

    /// Write a value to a cgroup knob file.
    pub fn write(&self, key: &str, value: &str) -> Result<()> {
        let path = self.0.join(key);
        std::fs::write(&path, value).map_err(|e| SchedulerError::CgroupWrite {
            path: self.0.clone(),
            key: key.to_string(),
            reason: e.to_string(),
        })
    }

    /// Read a cgroup knob file.
    pub fn read(&self, key: &str) -> Result<String> {
        let path = self.0.join(key);
        std::fs::read_to_string(&path).map_err(|e| SchedulerError::CgroupWrite {
            path: self.0.clone(),
            key: key.to_string(),
            reason: e.to_string(),
        })
    }

    /// Add a PID to this cgroup.
    pub fn add_pid(&self, pid: u32) -> Result<()> {
        self.write("cgroup.procs", &pid.to_string())
    }
}

/// RAII guard that cleans up a cgroup directory on drop.
pub struct CgroupGuard(CgroupPath);

impl CgroupGuard {
    pub fn new(cg: CgroupPath) -> Self {
        Self(cg)
    }

    /// Consume the guard without deleting the cgroup.
    pub fn disarm(self) {
        std::mem::forget(self);
    }
}

impl Drop for CgroupGuard {
    fn drop(&mut self) {
        if let Err(e) = self.0.delete() {
            warn!(path = ?self.0.path(), error = %e, "cgroup cleanup failed on drop");
        }
    }
}

// ── cgroup v2 knob helpers ──────────────────────────────────────────────────

/// Set cpu.max: "QUOTA PERIOD" or "max PERIOD" for unlimited.
pub fn set_cpu_max(cg: &CgroupPath, quota_us: i64, period_us: u64) -> Result<()> {
    let value = if quota_us < 0 {
        format!("max {period_us}")
    } else {
        format!("{quota_us} {period_us}")
    };
    cg.write("cpu.max", &value)
}

/// Set memory.max in bytes, or "max" for unlimited.
pub fn set_memory_max(cg: &CgroupPath, bytes: i64) -> Result<()> {
    let value = if bytes < 0 {
        "max".to_string()
    } else {
        bytes.to_string()
    };
    cg.write("memory.max", &value)
}

/// Set memory.high (soft limit — triggers reclaim before hard max).
pub fn set_memory_high(cg: &CgroupPath, bytes: i64) -> Result<()> {
    let value = if bytes < 0 {
        "max".to_string()
    } else {
        bytes.to_string()
    };
    cg.write("memory.high", &value)
}

/// Set cpu.weight (range 1–10000, default 100).
pub fn set_cpu_weight(cg: &CgroupPath, weight: u64) -> Result<()> {
    cg.write("cpu.weight", &weight.to_string())
}

/// Read usage_usec from cpu.stat.
pub fn get_cpu_usage_usec(cg: &CgroupPath) -> Result<u64> {
    let stat = cg.read("cpu.stat")?;
    for line in stat.lines() {
        if let Some(rest) = line.strip_prefix("usage_usec ") {
            return rest
                .trim()
                .parse::<u64>()
                .map_err(|e| SchedulerError::CgroupWrite {
                    path: cg.path().to_path_buf(),
                    key: "cpu.stat".to_string(),
                    reason: format!("parse usage_usec: {e}"),
                });
        }
    }
    Ok(0)
}

/// Read memory.current (bytes).
pub fn get_memory_current(cg: &CgroupPath) -> Result<u64> {
    let val = cg.read("memory.current")?;
    val.trim()
        .parse::<u64>()
        .map_err(|e| SchedulerError::CgroupWrite {
            path: cg.path().to_path_buf(),
            key: "memory.current".to_string(),
            reason: format!("parse: {e}"),
        })
}

/// Read memory.peak (bytes).
pub fn get_memory_peak(cg: &CgroupPath) -> Result<u64> {
    let val = cg.read("memory.peak")?;
    val.trim()
        .parse::<u64>()
        .map_err(|e| SchedulerError::CgroupWrite {
            path: cg.path().to_path_buf(),
            key: "memory.peak".to_string(),
            reason: format!("parse: {e}"),
        })
}

/// Read cumulative rbytes/wbytes from cgroup v2 `io.stat`.
/// Returns `(read_bytes, write_bytes)`; gracefully returns `(0, 0)` if the
/// file is absent or the cgroup has no IO accounting.
pub fn get_io_stat(cg: &CgroupPath) -> (u64, u64) {
    let stat = match cg.read("io.stat") {
        Ok(s) => s,
        Err(_) => return (0, 0),
    };
    let (mut rb, mut wb) = (0u64, 0u64);
    for line in stat.lines() {
        for token in line.split_whitespace() {
            if let Some(v) = token.strip_prefix("rbytes=") {
                rb += v.parse::<u64>().unwrap_or(0);
            } else if let Some(v) = token.strip_prefix("wbytes=") {
                wb += v.parse::<u64>().unwrap_or(0);
            }
        }
    }
    (rb, wb)
}

/// Read `memory.max`; returns `u64::MAX` when the file contains `"max"`.
pub fn get_memory_max(cg: &CgroupPath) -> u64 {
    cg.read("memory.max")
        .ok()
        .and_then(|s| {
            let s = s.trim();
            if s == "max" {
                None
            } else {
                s.parse().ok()
            }
        })
        .unwrap_or(u64::MAX)
}
