//! Native Linux metrics collector.
//!
//! Reads procfs and sysfs directly and publishes one immutable snapshot per
//! second. Rendering borrows the latest cached snapshot and never performs I/O.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::watch;

pub const COLLECTION_INTERVAL: Duration = Duration::from_secs(1);
pub const HISTORY_CAPACITY: usize = 300;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetricsSnapshot {
    pub captured_at: DateTime<Utc>,
    pub cpu: CpuMetrics,
    pub memory: MemoryMetrics,
    pub interfaces: Vec<NetworkInterfaceMetrics>,
    pub pki_degraded: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CpuMetrics {
    pub total_usage_pct: f32,
    pub per_core_usage_pct: Vec<f32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryMetrics {
    pub total_kib: u64,
    pub available_kib: u64,
    pub used_kib: u64,
}

impl MemoryMetrics {
    pub fn used_pct(&self) -> f32 {
        if self.total_kib == 0 {
            0.0
        } else {
            self.used_kib as f32 / self.total_kib as f32 * 100.0
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkInterfaceMetrics {
    pub name: String,
    /// Physical NICs and interfaces owned by the declarative network config
    /// are actionable. Kernel-created tunnel templates are display-only.
    pub monitored: bool,
    pub operstate: String,
    pub mac_address: String,
    pub mtu: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_bytes_per_sec: u64,
    pub tx_bytes_per_sec: u64,
}

#[derive(Debug, Clone, Default)]
struct CpuTimes {
    idle: u64,
    total: u64,
}

#[derive(Debug, Default)]
struct CollectorState {
    cpu: Vec<CpuTimes>,
    network: HashMap<String, (u64, u64)>,
}

pub type MetricsWatch = watch::Receiver<MetricsSnapshot>;

pub fn spawn() -> MetricsWatch {
    let (tx, rx) = watch::channel(MetricsSnapshot::default());

    tokio::spawn(async move {
        let mut state = CollectorState::default();
        let mut interval = tokio::time::interval(COLLECTION_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            let snapshot = collect(&mut state).await;
            if tx.send(snapshot).is_err() {
                break;
            }
        }
    });

    rx
}

async fn collect(state: &mut CollectorState) -> MetricsSnapshot {
    let stat = tokio::fs::read_to_string("/proc/stat")
        .await
        .unwrap_or_default();
    let meminfo = tokio::fs::read_to_string("/proc/meminfo")
        .await
        .unwrap_or_default();

    MetricsSnapshot {
        captured_at: Utc::now(),
        cpu: parse_cpu_metrics(&stat, &mut state.cpu),
        memory: parse_memory_metrics(&meminfo),
        interfaces: collect_network_metrics(&mut state.network).await,
        pki_degraded: Path::new("/run/katana/network-degraded").exists(),
    }
}

fn parse_cpu_metrics(contents: &str, previous: &mut Vec<CpuTimes>) -> CpuMetrics {
    let current: Vec<CpuTimes> = contents
        .lines()
        .take_while(|line| line.starts_with("cpu"))
        .filter_map(parse_cpu_line)
        .collect();
    if current.is_empty() {
        return CpuMetrics::default();
    }

    let usage: Vec<f32> = current
        .iter()
        .enumerate()
        .map(|(index, now)| cpu_usage_pct(previous.get(index), now))
        .collect();
    *previous = current;

    CpuMetrics {
        total_usage_pct: usage[0],
        per_core_usage_pct: usage.into_iter().skip(1).collect(),
    }
}

fn parse_cpu_line(line: &str) -> Option<CpuTimes> {
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|value| value.parse().ok())
        .collect();
    if values.len() < 4 {
        return None;
    }
    Some(CpuTimes {
        idle: values[3] + values.get(4).copied().unwrap_or(0),
        total: values.iter().sum(),
    })
}

fn cpu_usage_pct(previous: Option<&CpuTimes>, current: &CpuTimes) -> f32 {
    let Some(previous) = previous else {
        return 0.0;
    };
    let total = current.total.saturating_sub(previous.total);
    let idle = current.idle.saturating_sub(previous.idle);
    if total == 0 {
        0.0
    } else {
        (total.saturating_sub(idle)) as f32 / total as f32 * 100.0
    }
}

fn parse_memory_metrics(contents: &str) -> MemoryMetrics {
    let mut total_kib = 0;
    let mut available_kib = 0;
    for line in contents.lines() {
        if let Some(value) = line.strip_prefix("MemTotal:") {
            total_kib = parse_kib(value);
        } else if let Some(value) = line.strip_prefix("MemAvailable:") {
            available_kib = parse_kib(value);
        }
    }
    MemoryMetrics {
        total_kib,
        available_kib,
        used_kib: total_kib.saturating_sub(available_kib),
    }
}

fn parse_kib(value: &str) -> u64 {
    value
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .unwrap_or(0)
}

async fn collect_network_metrics(
    previous: &mut HashMap<String, (u64, u64)>,
) -> Vec<NetworkInterfaceMetrics> {
    let mut interfaces = Vec::new();
    let managed = managed_interface_names().await;
    let Ok(mut entries) = tokio::fs::read_dir("/sys/class/net").await else {
        return interfaces;
    };

    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        let root = entry.path();
        let monitored =
            tokio::fs::metadata(root.join("device")).await.is_ok() || managed.contains(&name);
        let operstate = read_trimmed(root.join("operstate")).await;
        let mac_address = read_trimmed(root.join("address")).await;
        let mtu = read_u64(root.join("mtu")).await;
        let rx_bytes = read_u64(root.join("statistics/rx_bytes")).await;
        let tx_bytes = read_u64(root.join("statistics/tx_bytes")).await;
        let (previous_rx, previous_tx) = previous
            .insert(name.clone(), (rx_bytes, tx_bytes))
            .unwrap_or((rx_bytes, tx_bytes));

        interfaces.push(NetworkInterfaceMetrics {
            name,
            monitored,
            operstate,
            mac_address,
            mtu,
            rx_bytes,
            tx_bytes,
            rx_bytes_per_sec: rx_bytes.saturating_sub(previous_rx),
            tx_bytes_per_sec: tx_bytes.saturating_sub(previous_tx),
        });
    }

    interfaces.sort_by(|a, b| a.name.cmp(&b.name));
    interfaces
}

async fn managed_interface_names() -> HashSet<String> {
    let mut names = HashSet::new();

    if let Ok(contents) = tokio::fs::read_to_string("/run/katana/network-state.json").await {
        if let Ok(state) = serde_json::from_str::<serde_json::Value>(&contents) {
            for pointer in ["/link/iface", "/address/iface"] {
                if let Some(name) = state.pointer(pointer).and_then(|value| value.as_str()) {
                    names.insert(name.to_string());
                }
            }
        }
    }

    if let Ok(contents) =
        tokio::fs::read_to_string("/run/katana/declarative-network-state.json").await
    {
        if let Ok(state) = serde_json::from_str::<serde_json::Value>(&contents) {
            if let Some(interfaces) = state.get("interfaces").and_then(|value| value.as_array()) {
                for interface in interfaces {
                    for field in ["desired_name", "resolved_name"] {
                        if let Some(name) = interface.get(field).and_then(|value| value.as_str()) {
                            names.insert(name.to_string());
                        }
                    }
                }
            }
        }
    }

    names
}

async fn read_trimmed(path: impl AsRef<Path>) -> String {
    tokio::fs::read_to_string(path)
        .await
        .unwrap_or_default()
        .trim()
        .to_string()
}

async fn read_u64(path: impl AsRef<Path>) -> u64 {
    read_trimmed(path).await.parse().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_memory_usage_from_memavailable() {
        let metrics = parse_memory_metrics("MemTotal: 1000 kB\nMemAvailable: 250 kB\n");
        assert_eq!(metrics.total_kib, 1000);
        assert_eq!(metrics.available_kib, 250);
        assert_eq!(metrics.used_kib, 750);
        assert_eq!(metrics.used_pct(), 75.0);
    }

    #[test]
    fn computes_total_and_per_core_cpu_deltas() {
        let mut previous = Vec::new();
        parse_cpu_metrics("cpu  10 0 10 80\ncpu0 10 0 10 80\n", &mut previous);
        let metrics = parse_cpu_metrics("cpu  30 0 10 160\ncpu0 30 0 10 160\n", &mut previous);

        assert_eq!(metrics.total_usage_pct, 20.0);
        assert_eq!(metrics.per_core_usage_pct, vec![20.0]);
    }
}
