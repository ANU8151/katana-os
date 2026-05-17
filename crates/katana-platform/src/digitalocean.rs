use std::collections::HashMap;

use crate::qemu::{configure_dhcp, hostname};
use crate::{Platform, PlatformError, PlatformInfo};

pub struct DigitalOceanPlatform;

#[async_trait::async_trait]
impl Platform for DigitalOceanPlatform {
    fn name(&self) -> &'static str {
        "digitalocean"
    }

    async fn configure_network(&self) -> Result<(), PlatformError> {
        configure_dhcp()
    }

    async fn platform_info(&self) -> Result<PlatformInfo, PlatformError> {
        let info = tokio::time::timeout(std::time::Duration::from_secs(5), fetch_do_metadata())
            .await
            .unwrap_or_else(|_| {
                tracing::warn!(
                    "DigitalOcean metadata fetch timed out — running without instance metadata"
                );
                Ok(DoMetadata::default())
            })?;

        let mut labels = HashMap::new();
        labels.insert("katana.io/platform".to_string(), "digitalocean".to_string());
        if let Some(ref r) = info.region {
            labels.insert("katana.io/region".to_string(), r.clone());
        }
        if let Some(ref t) = info.droplet_size {
            labels.insert("katana.io/instance-type".to_string(), t.clone());
        }

        Ok(PlatformInfo {
            platform: "digitalocean".to_string(),
            hostname: info
                .hostname
                .unwrap_or_else(|| hostname().unwrap_or_default()),
            kvm_available: crate::kvm_available(),
            instance_id: info.droplet_id,
            region: info.region,
            zone: None,
            instance_type: info.droplet_size,
            userdata: info.userdata,
            labels,
        })
    }
}

#[derive(Default)]
struct DoMetadata {
    hostname: Option<String>,
    droplet_id: Option<String>,
    region: Option<String>,
    droplet_size: Option<String>,
    userdata: Option<String>,
}

async fn fetch_do_metadata() -> Result<DoMetadata, PlatformError> {
    let get = |path: &str| -> Option<String> {
        let url = format!("http://169.254.169.254/metadata/v1/{path}");
        std::process::Command::new("/bin/busybox")
            .args(["wget", "-q", "-O", "-", &url])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    };

    Ok(DoMetadata {
        hostname: get("hostname"),
        droplet_id: get("id"),
        region: get("region"),
        droplet_size: get("dns/nameservers"), // DO doesn't expose size via metadata v1
        userdata: get("user-data"),
    })
}
