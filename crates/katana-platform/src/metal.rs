use crate::qemu::{configure_dhcp, hostname};
use crate::{Platform, PlatformError, PlatformInfo};

pub struct BareMetalPlatform;

#[async_trait::async_trait]
impl Platform for BareMetalPlatform {
    fn name(&self) -> &'static str {
        "metal"
    }

    async fn configure_network(&self) -> Result<(), PlatformError> {
        configure_dhcp()
    }

    async fn platform_info(&self) -> Result<PlatformInfo, PlatformError> {
        let mut labels = std::collections::HashMap::new();
        labels.insert("katana.io/platform".to_string(), "metal".to_string());
        Ok(PlatformInfo {
            platform: "metal".to_string(),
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
