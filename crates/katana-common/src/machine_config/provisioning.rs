//! Schema for the initial v1alpha1 provisioning request.

use serde::{Deserialize, Serialize};

use super::{
    ClusterSpec, ConfigError, InstallConfig, MachineSpec, CURRENT_API_VERSION, CURRENT_KIND,
};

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
    /// Translate the bootstrap input into the desired state consumed at boot.
    pub fn to_machine_config(&self) -> super::MachineConfig {
        super::MachineConfig {
            api_version: Some(CURRENT_API_VERSION.into()),
            kind: Some(CURRENT_KIND.into()),
            machine: MachineSpec {
                hostname: self
                    .machine
                    .network
                    .as_ref()
                    .and_then(|net| net.hostname.clone()),
                install: Some(InstallConfig {
                    disk: self.machine.install.disk.clone(),
                    ..Default::default()
                }),
                cluster: self
                    .cluster
                    .as_ref()
                    .map_or_else(ClusterSpec::default, |cluster| ClusterSpec {
                        name: Some(cluster.name.clone()),
                        endpoint: cluster.endpoint.clone(),
                        ..Default::default()
                    }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provisioned_settings_survive_canonical_config_loading() {
        let input: MachineConfig = serde_yaml::from_str(
            "version: v1alpha1\nmachine:\n  type: worker\n  install:\n    disk: /dev/vda\n    wipe: false\n  network:\n    hostname: test-node\ncluster:\n  name: test-cluster\n  endpoint: https://node.example:50051\n",
        )
        .unwrap();
        let yaml = serde_yaml::to_string(&input.to_machine_config()).unwrap();
        let loaded = super::super::parse_machine_config(&yaml).unwrap();
        super::super::validate(&loaded).unwrap();
        assert_eq!(loaded.machine.hostname.as_deref(), Some("test-node"));
        assert_eq!(loaded.machine.install.unwrap().disk, "/dev/vda");
        assert_eq!(loaded.machine.cluster.name.as_deref(), Some("test-cluster"));
        assert_eq!(
            loaded.machine.cluster.endpoint.as_deref(),
            Some("https://node.example:50051")
        );
    }
}
