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
    NetworkLink,
    NetworkAddress,
    NetworkLease,
    StateDisk,
    PkiIdentity,
    RuntimeStatus,
    RuntimeClass,
    FactoryArtifact,
    UpgradeHealthPolicy,
    ExtensionStatus,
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
pub struct ResourceRef {
    pub kind: ResourceKind,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResourceDependency {
    pub resource: ResourceRef,
    pub required_phase: ResourcePhase,
}

#[derive(Debug, Clone, Serialize)]
pub struct MachineResource {
    pub kind: ResourceKind,
    pub name: String,
    pub phase: ResourcePhase,
    pub observed_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub dependencies: Vec<ResourceDependency>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Value>,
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
            dependencies: Vec::new(),
            spec: None,
            status: Some(details.clone()),
            details: Some(details),
        }
    }

    pub fn service(name: impl Into<String>, phase: ResourcePhase, details: Value) -> Self {
        Self::new(ResourceKind::Service, name, phase, details)
    }

    pub fn with_spec(mut self, spec: Value) -> Self {
        self.spec = Some(spec);
        self
    }

    pub fn with_dependencies(mut self, dependencies: Vec<ResourceDependency>) -> Self {
        self.dependencies = dependencies;
        self
    }
}

pub fn write_snapshot(resources: &[MachineResource]) {
    let Ok(json) = serde_json::to_vec(resources) else {
        return;
    };
    let _ = std::fs::create_dir_all("/run/katana");
    let tmp = format!(
        "/run/katana/.machine-resources.json.{}.tmp",
        std::process::id()
    );
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(tmp, "/run/katana/machine-resources.json");
    }
}

pub fn dependency(
    kind: ResourceKind,
    name: impl Into<String>,
    required_phase: ResourcePhase,
) -> ResourceDependency {
    ResourceDependency {
        resource: ResourceRef {
            kind,
            name: name.into(),
        },
        required_phase,
    }
}
