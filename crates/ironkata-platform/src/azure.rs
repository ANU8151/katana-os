use crate::{Platform, PlatformError, PlatformInfo};
use crate::qemu::{configure_dhcp, hostname};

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
        // Azure IMDS: http://169.254.169.254/metadata/instance?api-version=2021-02-01
        // Short timeout so bare-metal doesn't hang.
        let info = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fetch_imds_info(),
        )
        .await
        .unwrap_or_else(|_| {
            tracing::warn!("Azure IMDS fetch timed out — running without instance metadata");
            Ok(AzureImdsInfo::default())
        })?;

        Ok(PlatformInfo {
            platform: "azure".to_string(),
            hostname: info.hostname.unwrap_or_else(|| hostname().unwrap_or_default()),
            instance_id: info.vm_id,
            region: info.location,
        })
    }
}

#[derive(Default)]
struct AzureImdsInfo {
    hostname: Option<String>,
    vm_id: Option<String>,
    location: Option<String>,
}

async fn fetch_imds_info() -> Result<AzureImdsInfo, PlatformError> {
    let out = std::process::Command::new("/bin/busybox")
        .args([
            "wget", "-q", "-O", "-",
            "--header", "Metadata: true",
            "http://169.254.169.254/metadata/instance?api-version=2021-02-01&format=json",
        ])
        .output()
        .map_err(|e| PlatformError::Metadata(format!("wget Azure IMDS: {e}")))?;

    if !out.status.success() || out.stdout.is_empty() {
        return Ok(AzureImdsInfo::default());
    }

    // Minimal parse — avoid pulling in serde_json for a large struct.
    let body = String::from_utf8_lossy(&out.stdout);
    let extract = |key: &str| -> Option<String> {
        let needle = format!("\"{key}\":\"");
        let start = body.find(&needle)? + needle.len();
        let end = body[start..].find('"')? + start;
        Some(body[start..end].to_string())
    };

    Ok(AzureImdsInfo {
        hostname: extract("computerName"),
        vm_id: extract("vmId"),
        location: extract("location"),
    })
}
