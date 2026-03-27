//! Performance controllers (Talos-style).
//!
//! - [`CpuPerfController`] — tracks per-core CPU usage and load averages.
//! - [`MemoryPerfController`] — tracks memory usage and pressure stall info.

mod cpu;
mod memory;

pub use cpu::CpuPerfController;
pub use memory::MemoryPerfController;

use serde::{Deserialize, Serialize};

pub const RES_CPU_PERF: &str = "CpuPerf";
pub const RES_MEMORY_PERF: &str = "MemoryPerf";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CpuPerfSpec {
    /// Number of logical CPUs.
    pub num_cpus: u32,
    /// 1-minute load average.
    pub load_1: f64,
    /// 5-minute load average.
    pub load_5: f64,
    /// 15-minute load average.
    pub load_15: f64,
    /// Overall CPU usage percentage (0.0-100.0).
    pub usage_percent: f64,
    /// Per-core usage (index = core number).
    pub per_core_percent: Vec<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryPerfSpec {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub used_bytes: u64,
    pub usage_percent: f64,
    pub swap_total_bytes: u64,
    pub swap_used_bytes: u64,
    /// PSI (Pressure Stall Information) — memory pressure avg10.
    pub psi_some_avg10: f64,
    pub psi_full_avg10: f64,
}
