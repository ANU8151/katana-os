//! Polls `/run/katana/service-status.json` for live service state.

use serde::Deserialize;

const STATUS_FILE: &str = "/run/katana/service-status.json";

/// One row from the status JSON written by katana-init's ServiceManager.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ServiceStatus {
    pub name: String,
    /// Free-form string: "running", "pending", "stopped", "failed: …",
    /// "restarting(attempt=N)".
    pub state: String,
    pub pid: u32,
    pub restart_count: u32,
}

/// Read the current snapshot from disk (returns empty vec on error).
pub fn read_all() -> Vec<ServiceStatus> {
    let content = std::fs::read_to_string(STATUS_FILE).unwrap_or_default();
    serde_json::from_str(&content).unwrap_or_default()
}

/// Classify a state string into a simplified variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateKind {
    Running,
    Disabled,
    Pending,
    Restarting,
    Stopped,
    Failed,
}

impl ServiceStatus {
    pub fn kind(&self) -> StateKind {
        let s = self.state.as_str();
        if s == "running" {
            StateKind::Running
        } else if s == "disabled" {
            StateKind::Disabled
        } else if s == "pending" {
            StateKind::Pending
        } else if s.starts_with("restarting") {
            StateKind::Restarting
        } else if s == "stopped" || s.starts_with("stopped(") {
            StateKind::Stopped
        } else {
            StateKind::Failed
        }
    }
}
