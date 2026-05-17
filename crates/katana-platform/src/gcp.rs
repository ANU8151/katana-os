use std::collections::HashMap;

use crate::qemu::{configure_dhcp, hostname};
use crate::{Platform, PlatformError, PlatformInfo};

pub struct GcpPlatform;

#[async_trait::async_trait]
impl Platform for GcpPlatform {
    fn name(&self) -> &'static str {
        "gcp"
    }

    async fn configure_network(&self) -> Result<(), PlatformError> {
        configure_dhcp()
    }

    async fn platform_info(&self) -> Result<PlatformInfo, PlatformError> {
        let info = tokio::time::timeout(std::time::Duration::from_secs(5), fetch_gcp_metadata())
            .await
            .unwrap_or_else(|_| {
                tracing::warn!("GCP metadata fetch timed out — running without instance metadata");
                Ok(GcpMetadata::default())
            })?;

        let mut labels = HashMap::new();
        if let Some(ref r) = info.zone {
            // GCP zone is projects/<id>/zones/<zone>, extract last segment.
            let zone_short = r.rsplit('/').next().unwrap_or(r);
            labels.insert("katana.io/zone".to_string(), zone_short.to_string());
            // Derive region from zone (e.g. us-central1-a → us-central1).
            if let Some(pos) = zone_short.rfind('-') {
                labels.insert(
                    "katana.io/region".to_string(),
                    zone_short[..pos].to_string(),
                );
            }
        }
        if let Some(ref t) = info.machine_type {
            let short = t.rsplit('/').next().unwrap_or(t);
            labels.insert("katana.io/instance-type".to_string(), short.to_string());
        }
        labels.insert("katana.io/platform".to_string(), "gcp".to_string());

        let zone_short = info
            .zone
            .as_deref()
            .map(|z| z.rsplit('/').next().unwrap_or(z).to_string());
        let region = zone_short
            .as_deref()
            .and_then(|z| z.rfind('-').map(|pos| z[..pos].to_string()));

        Ok(PlatformInfo {
            platform: "gcp".to_string(),
            hostname: info
                .hostname
                .unwrap_or_else(|| hostname().unwrap_or_default()),
            kvm_available: crate::kvm_available(),
            instance_id: info.instance_id,
            region,
            zone: zone_short,
            instance_type: info
                .machine_type
                .as_deref()
                .map(|t| t.rsplit('/').next().unwrap_or(t).to_string()),
            userdata: info.userdata,
            labels,
        })
    }
}

#[derive(Default)]
struct GcpMetadata {
    hostname: Option<String>,
    instance_id: Option<String>,
    zone: Option<String>,
    machine_type: Option<String>,
    userdata: Option<String>,
}

async fn fetch_gcp_metadata() -> Result<GcpMetadata, PlatformError> {
    let get = |path: &str| -> Option<String> {
        let url = format!("http://metadata.google.internal/computeMetadata/v1/{path}");
        std::process::Command::new("/bin/busybox")
            .args([
                "wget",
                "-q",
                "-O",
                "-",
                "--header",
                "Metadata-Flavor: Google",
                &url,
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    };

    Ok(GcpMetadata {
        hostname: get("instance/hostname"),
        instance_id: get("instance/id").map(|s| s.to_string()),
        zone: get("instance/zone"),
        machine_type: get("instance/machine-type"),
        userdata: get("instance/attributes/user-data"),
    })
}
