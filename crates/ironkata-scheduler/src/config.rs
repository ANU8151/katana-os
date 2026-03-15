use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Configuration for the resource scheduler.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulerConfig {
    /// vCPUs reserved for IronKata system services.
    pub system_reserved_cpu: f64,

    /// GiB of RAM reserved for IronKata system services.
    pub system_reserved_ram_gib: f64,

    /// Root of the cgroup v2 hierarchy for IronKata workloads.
    pub cgroup_root: PathBuf,

    /// Whether Guaranteed workloads get exclusive CPU cores.
    pub cpuset_exclusive: bool,

    /// Overcommit ratio for Burstable/BestEffort workloads.
    pub overcommit_ratio: f64,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            system_reserved_cpu: 0.5,
            system_reserved_ram_gib: 0.5,
            cgroup_root: PathBuf::from("/sys/fs/cgroup/ironkata"),
            cpuset_exclusive: true,
            overcommit_ratio: 1.5,
        }
    }
}

impl SchedulerConfig {
    /// Load scheduler config from a YAML file, falling back to defaults.
    pub fn load(path: &str) -> Self {
        let path = std::path::Path::new(path);
        if path.exists() {
            match std::fs::read_to_string(path) {
                Ok(data) => match serde_yaml::from_str(&data) {
                    Ok(cfg) => return cfg,
                    Err(e) => {
                        tracing::warn!(error = %e, "invalid scheduler config, using defaults");
                    }
                },
                Err(e) => {
                    tracing::warn!(error = %e, "cannot read scheduler config, using defaults");
                }
            }
        }
        Self::default()
    }
}
