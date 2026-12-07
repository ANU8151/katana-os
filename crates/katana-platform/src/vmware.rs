use std::collections::HashMap;

use crate::qemu::{configure_dhcp, hostname};
use crate::{Platform, PlatformError, PlatformInfo};

pub struct VmwarePlatform;

#[async_trait::async_trait]
impl Platform for VmwarePlatform {
    fn name(&self) -> &'static str {
        "vmware"
    }

    async fn configure_network(&self) -> Result<(), PlatformError> {
        configure_dhcp()
    }

    async fn platform_info(&self) -> Result<PlatformInfo, PlatformError> {
        let mut labels = HashMap::new();
        labels.insert("katana.io/platform".to_string(), "vmware".to_string());

        // Try to read guest info via rpctool (VMware open-vm-tools).
        let instance_id = rpctool_get("guestinfo.hostname");

        Ok(PlatformInfo {
            platform: "vmware".to_string(),
            hostname: instance_id
                .clone()
                .unwrap_or_else(|| hostname().unwrap_or_default()),
            kvm_available: crate::kvm_available(),
            instance_id: rpctool_get("guestinfo.instance-id"),
            region: None,
            zone: None,
            instance_type: None,
            userdata: rpctool_get("guestinfo.userdata"),
            labels,
        })
    }
}

/// Read a VMware guestinfo key via `rpctool`.
///
/// rpctool is part of open-vm-tools; if not present, returns None gracefully.
fn rpctool_get(key: &str) -> Option<String> {
    let arg = format!("info-get {key}");
    std::process::Command::new("rpctool")
        .arg(&arg)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}
