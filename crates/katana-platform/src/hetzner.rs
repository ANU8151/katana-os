use std::collections::HashMap;

use crate::qemu::{configure_dhcp, hostname};
use crate::{Platform, PlatformError, PlatformInfo};

pub struct HetznerPlatform;

#[async_trait::async_trait]
impl Platform for HetznerPlatform {
    fn name(&self) -> &'static str {
        "hetzner"
    }

    async fn configure_network(&self) -> Result<(), PlatformError> {
        configure_dhcp()
    }

    async fn platform_info(&self) -> Result<PlatformInfo, PlatformError> {
        let info =
            tokio::time::timeout(std::time::Duration::from_secs(5), fetch_hetzner_metadata())
                .await
                .unwrap_or_else(|_| {
                    tracing::warn!(
                        "Hetzner metadata fetch timed out — running without instance metadata"
                    );
                    Ok(HetznerMetadata::default())
                })?;

        let mut labels = HashMap::new();
        labels.insert("katana.io/platform".to_string(), "hetzner".to_string());
        if let Some(ref r) = info.region {
            labels.insert("katana.io/region".to_string(), r.clone());
        }
        if let Some(ref z) = info.zone {
            labels.insert("katana.io/zone".to_string(), z.clone());
        }
        if let Some(ref t) = info.instance_type {
            labels.insert("katana.io/instance-type".to_string(), t.clone());
        }

        Ok(PlatformInfo {
            platform: "hetzner".to_string(),
            hostname: info
                .hostname
                .unwrap_or_else(|| hostname().unwrap_or_default()),
            kvm_available: crate::kvm_available(),
            instance_id: info.instance_id,
            region: info.region,
            zone: info.zone,
            instance_type: info.instance_type,
            userdata: info.userdata,
            labels,
        })
    }
}

#[derive(Default)]
struct HetznerMetadata {
    hostname: Option<String>,
    instance_id: Option<String>,
    region: Option<String>,
    zone: Option<String>,
    instance_type: Option<String>,
    userdata: Option<String>,
}

async fn fetch_hetzner_metadata() -> Result<HetznerMetadata, PlatformError> {
    // Hetzner Cloud metadata service at 169.254.169.254.
    let get = |path: &str| -> Option<String> {
        let url = format!("http://169.254.169.254/hetzner/v1/metadata/{path}");
        std::process::Command::new("/bin/busybox")
            .args(["wget", "-q", "-O", "-", &url])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    };

    Ok(HetznerMetadata {
        hostname: get("hostname"),
        instance_id: get("instance-id"),
        region: get("region"),
        zone: get("availability-zone"),
        instance_type: get("instance-type"),
        userdata: get("user-data"),
    })
}
