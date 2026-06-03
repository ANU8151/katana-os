use crate::{Platform, PlatformError, PlatformInfo};

pub struct QemuPlatform;

#[async_trait::async_trait]
impl Platform for QemuPlatform {
    fn name(&self) -> &'static str {
        "qemu"
    }

    async fn configure_network(&self) -> Result<(), PlatformError> {
        configure_dhcp()
    }

    async fn platform_info(&self) -> Result<PlatformInfo, PlatformError> {
        let mut labels = std::collections::HashMap::new();
        labels.insert("katana.io/platform".to_string(), "qemu".to_string());
        Ok(PlatformInfo {
            platform: "qemu".to_string(),
            hostname: hostname()?,
            kvm_available: crate::kvm_available(),
            instance_id: None,
            region: None,
            zone: None,
            instance_type: None,
            userdata: None,
            labels,
        })
    }
}

/// Legacy platform hook retained for the `Platform` trait.
///
/// Networking is owned by the persistent `katana-network` daemon. Boot must not
/// block here or depend on shell tools such as `/bin/ip` or busybox `udhcpc`.
pub(crate) fn configure_dhcp() -> Result<(), PlatformError> {
    tracing::debug!("platform configure_network delegated to katana-network");
    Ok(())
}

pub(crate) fn hostname() -> Result<String, PlatformError> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .map_err(|e| PlatformError::Network(format!("cannot read hostname: {e}")))
}
