use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum ResourceKind {
    MachineConfig,
    BootMetadata,
    Service,
    NetworkAddress,
    StateDisk,
    PkiIdentity,
    RuntimeStatus,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum ResourcePhase {
    Pending,
    Running,
    Reconciling,
    Degraded,
    Failed,
    Stopped,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct MachineResource {
    pub kind: ResourceKind,
    pub name: String,
    pub phase: ResourcePhase,
    pub observed_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl MachineResource {
    pub fn new(
        kind: ResourceKind,
        name: impl Into<String>,
        phase: ResourcePhase,
        details: Value,
    ) -> Self {
        Self {
            kind,
            name: name.into(),
            phase,
            observed_at: Utc::now(),
            details: Some(details),
        }
    }

    pub fn service(name: impl Into<String>, phase: ResourcePhase, details: Value) -> Self {
        Self::new(ResourceKind::Service, name, phase, details)
    }
}

pub fn write_snapshot(resources: &[MachineResource]) {
    if let Ok(json) = serde_json::to_string(resources) {
        let _ = std::fs::write("/run/katana/machine-resources.json", json);
    }
}
