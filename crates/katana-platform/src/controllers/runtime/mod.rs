//! Runtime controllers (Talos-style).
//!
//! - [`KernelModuleController`] — loads/unloads kernel modules from MachineConfig.
//! - [`KernelParamController`] — applies sysctl settings from MachineConfig.
//! - [`MachineStatusController`] — aggregates system status as a resource.
//! - [`DiagnosticsController`] — collects dmesg, mounts, df on demand.
//! - [`WatchdogController`] — manages hardware watchdog from resource state.
//! - [`ExtensionStatusController`] — tracks extension service health.
//! - [`KmsgLogController`] — kernel ring buffer monitoring.
//! - [`EventsSinkController`] — system event aggregation.
//! - [`UniqueTokenController`] — per-boot unique token generation.

mod diagnostics;
mod events_sink;
mod extension_status;
mod kernel_module;
mod kernel_param;
mod kmsg_log;
mod machine_status;
mod unique_token;
mod watchdog_ctrl;

pub use diagnostics::DiagnosticsController;
pub use events_sink::EventsSinkController;
pub use extension_status::ExtensionStatusController;
pub use kernel_module::KernelModuleController;
pub use kernel_param::KernelParamController;
pub use kmsg_log::KmsgLogController;
pub use machine_status::MachineStatusController;
pub use unique_token::UniqueTokenController;
pub use watchdog_ctrl::WatchdogController;

use serde::{Deserialize, Serialize};

pub const RES_KERNEL_MODULE: &str = "KernelModule";
pub const RES_KERNEL_PARAM: &str = "KernelParam";
pub const RES_MACHINE_STATUS: &str = "MachineStatus";
pub const RES_DIAGNOSTICS: &str = "Diagnostics";
pub const RES_WATCHDOG: &str = "Watchdog";
pub const RES_EXTENSION_STATUS: &str = "ExtensionStatus";
pub const RES_KMSG_LOG: &str = "KmsgLog";
pub const RES_EVENTS_SINK: &str = "EventsSink";
pub const RES_UNIQUE_TOKEN: &str = "UniqueToken";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelModuleSpec {
    pub name: String,
    pub loaded: bool,
    pub parameters: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelParamSpec {
    pub key: String,
    pub value: String,
    pub applied: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineStatusSpec {
    pub boot_phase: String,
    pub uptime_secs: u64,
    pub version: String,
    pub hostname: String,
    pub platform: String,
    pub kvm_available: bool,
    pub controllers_running: u32,
    pub services_healthy: u32,
    pub services_total: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticsSpec {
    pub dmesg: String,
    pub mounts: String,
    pub df: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchdogSpec {
    pub enabled: bool,
    pub timeout_secs: u64,
    pub last_feed: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionStatusSpec {
    pub name: String,
    pub running: bool,
    pub healthy: bool,
    pub version: String,
    pub image: String,
    pub digest: String,
    pub compatible_version: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KmsgLogSpec {
    pub lines: Vec<String>,
    pub error_count: u32,
    pub warning_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventsSinkSpec {
    pub total_events: u64,
    pub last_event_epoch: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UniqueTokenSpec {
    pub token: String,
    pub boot_id: String,
}
