use crate::{Platform, PlatformError, PlatformInfo};
use crate::qemu::{configure_dhcp, hostname};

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
        Ok(PlatformInfo {
            platform: "metal".to_string(),
            hostname: hostname()?,
            instance_id: None,
            region: None,
        })
    }
}
