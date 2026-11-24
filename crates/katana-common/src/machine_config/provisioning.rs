//! Schema for the initial v1alpha1 provisioning request.

use serde::{Deserialize, Serialize};

use super::ConfigError;

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MachineConfig {
    pub version: String,
    pub machine: Machine,
    pub cluster: Option<Cluster>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    #[serde(rename = "type")]
    pub role: MachineRole,
    pub install: Install,
    pub network: Option<Network>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MachineRole {
    Controlplane,
    Worker,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Install {
    pub disk: String,
    #[serde(default = "wipe_by_default")]
    pub wipe: bool,
}

fn wipe_by_default() -> bool {
    true
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Network {
    pub hostname: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Cluster {
    pub name: String,
    pub endpoint: Option<String>,
}

impl MachineConfig {
    /// Validate fields that can be checked on the operator's machine.
    pub fn validate_schema(&self) -> Result<(), ConfigError> {
        if self.version != "v1alpha1" {
            return Err(ConfigError::Validation("version must be v1alpha1".into()));
        }
        self.disk_name().map(|_| ())
    }

    pub fn disk_name(&self) -> Result<&str, ConfigError> {
        let disk = &self.machine.install.disk;
        disk.strip_prefix("/dev/")
            .filter(|name| {
                name.as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                    && name.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                    })
            })
            .ok_or_else(|| {
                ConfigError::Validation(format!(
                    "machine.install.disk must name a whole block device directly under /dev/: {disk}"
                ))
            })
    }
}
