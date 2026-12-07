use std::collections::HashMap;

use crate::qemu::{configure_dhcp, hostname};
use crate::{Platform, PlatformError, PlatformInfo};

/// NoCloud platform — cloud-init datasource for local/offline provisioning.
///
/// Reads configuration from a mounted `cidata` volume (ISO or FAT partition
/// with label `cidata` or `CIDATA`). This is the standard way to pass
/// user-data to a VM without a cloud IMDS.
pub struct NoCloudPlatform;

#[async_trait::async_trait]
impl Platform for NoCloudPlatform {
    fn name(&self) -> &'static str {
        "nocloud"
    }

    async fn configure_network(&self) -> Result<(), PlatformError> {
        configure_dhcp()
    }

    async fn platform_info(&self) -> Result<PlatformInfo, PlatformError> {
        let mut labels = HashMap::new();
        labels.insert("katana.io/platform".to_string(), "nocloud".to_string());

        let meta = read_nocloud_meta();
        let userdata = read_nocloud_userdata();

        let instance_id = meta
            .as_ref()
            .and_then(|m| extract_yaml_field(m, "instance-id"));
        let local_hostname = meta
            .as_ref()
            .and_then(|m| extract_yaml_field(m, "local-hostname"));

        Ok(PlatformInfo {
            platform: "nocloud".to_string(),
            hostname: local_hostname.unwrap_or_else(|| hostname().unwrap_or_default()),
            kvm_available: crate::kvm_available(),
            instance_id,
            region: None,
            zone: None,
            instance_type: None,
            userdata,
            labels,
        })
    }
}

/// Standard mount points where cidata volume may be mounted.
const CIDATA_PATHS: &[&str] = &["/run/katana/cidata", "/media/cidata", "/mnt/cidata"];

fn find_cidata_dir() -> Option<&'static str> {
    CIDATA_PATHS
        .iter()
        .find(|p| std::path::Path::new(p).join("meta-data").exists())
        .copied()
}

fn read_nocloud_meta() -> Option<String> {
    let dir = find_cidata_dir()?;
    std::fs::read_to_string(format!("{dir}/meta-data")).ok()
}

fn read_nocloud_userdata() -> Option<String> {
    let dir = find_cidata_dir()?;
    std::fs::read_to_string(format!("{dir}/user-data"))
        .ok()
        .filter(|s| !s.is_empty())
}

/// Minimal YAML field extraction (avoids pulling in a YAML parser).
///
/// Handles simple `key: value` lines. Not a full parser.
fn extract_yaml_field(content: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}:");
    content
        .lines()
        .find(|line| line.trim_start().starts_with(&prefix))
        .map(|line| {
            line.trim_start()
                .strip_prefix(&prefix)
                .unwrap_or("")
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
}
