use std::collections::HashMap;

use crate::qemu::{configure_dhcp, hostname};
use crate::{Platform, PlatformError, PlatformInfo};

pub struct AzurePlatform;

#[async_trait::async_trait]
impl Platform for AzurePlatform {
    fn name(&self) -> &'static str {
        "azure"
    }

    async fn configure_network(&self) -> Result<(), PlatformError> {
        configure_dhcp()
    }

    async fn platform_info(&self) -> Result<PlatformInfo, PlatformError> {
        let info = tokio::time::timeout(std::time::Duration::from_secs(5), fetch_imds_info())
            .await
            .unwrap_or_else(|_| {
                tracing::warn!("Azure IMDS fetch timed out — running without instance metadata");
                Ok(AzureImdsInfo::default())
            })?;

        let mut labels = HashMap::new();
        labels.insert("katana.io/platform".to_string(), "azure".to_string());
        if let Some(ref r) = info.location {
            labels.insert("katana.io/region".to_string(), r.clone());
        }
        if let Some(ref z) = info.zone {
            labels.insert("katana.io/zone".to_string(), z.clone());
        }
        if let Some(ref t) = info.vm_size {
            labels.insert("katana.io/instance-type".to_string(), t.clone());
        }

        Ok(PlatformInfo {
            platform: "azure".to_string(),
            hostname: info
                .hostname
                .unwrap_or_else(|| hostname().unwrap_or_default()),
            kvm_available: crate::kvm_available(),
            instance_id: info.vm_id,
            region: info.location,
            zone: info.zone,
            instance_type: info.vm_size,
            userdata: info.custom_data,
            labels,
        })
    }
}

#[derive(Default)]
struct AzureImdsInfo {
    hostname: Option<String>,
    vm_id: Option<String>,
    location: Option<String>,
    zone: Option<String>,
    vm_size: Option<String>,
    custom_data: Option<String>,
}

async fn fetch_imds_info() -> Result<AzureImdsInfo, PlatformError> {
    let out = std::process::Command::new("/bin/busybox")
        .args([
            "wget",
            "-q",
            "-O",
            "-",
            "--header",
            "Metadata: true",
            "http://169.254.169.254/metadata/instance?api-version=2021-02-01&format=json",
        ])
        .output()
        .map_err(|e| PlatformError::Metadata(format!("wget Azure IMDS: {e}")))?;

    if !out.status.success() || out.stdout.is_empty() {
        return Ok(AzureImdsInfo::default());
    }

    let body = String::from_utf8_lossy(&out.stdout);
    let extract = |key: &str| -> Option<String> {
        let needle = format!("\"{key}\":\"");
        let start = body.find(&needle)? + needle.len();
        let end = body[start..].find('"')? + start;
        Some(body[start..end].to_string())
    };

    // Fetch userdata from the separate custom-data endpoint.
    let custom_data = {
        let ud_out = std::process::Command::new("/bin/busybox")
            .args([
                "wget", "-q", "-O", "-",
                "--header", "Metadata: true",
                "http://169.254.169.254/metadata/instance/compute/userData?api-version=2021-02-01&format=text",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty());
        ud_out
    };

    Ok(AzureImdsInfo {
        hostname: extract("computerName"),
        vm_id: extract("vmId"),
        location: extract("location"),
        zone: extract("zone"),
        vm_size: extract("vmSize"),
        custom_data,
    })
}
