use crate::{Platform, PlatformError, PlatformInfo};
use crate::qemu::{configure_dhcp, hostname};

pub struct AwsPlatform;

#[async_trait::async_trait]
impl Platform for AwsPlatform {
    fn name(&self) -> &'static str {
        "aws"
    }

    async fn configure_network(&self) -> Result<(), PlatformError> {
        configure_dhcp()
    }

    async fn platform_info(&self) -> Result<PlatformInfo, PlatformError> {
        // IMDSv2: put-token, then use token to query metadata.
        // Wrapped in a short timeout so a bare-metal machine with no IMDS doesn't hang.
        let info = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fetch_imds_info(),
        )
        .await
        .unwrap_or_else(|_| {
            tracing::warn!("AWS IMDS fetch timed out — running without instance metadata");
            Ok(ImdsInfo::default())
        })?;

        Ok(PlatformInfo {
            platform: "aws".to_string(),
            hostname: info.hostname.unwrap_or_else(|| hostname().unwrap_or_default()),
            instance_id: info.instance_id,
            region: info.region,
        })
    }
}

#[derive(Default)]
struct ImdsInfo {
    hostname: Option<String>,
    instance_id: Option<String>,
    region: Option<String>,
}

async fn fetch_imds_info() -> Result<ImdsInfo, PlatformError> {
    // IMDSv2 requires a PUT to get a session token first.
    // We use std::process::Command + curl (present in our busybox build) rather
    // than adding an HTTP client dependency to this crate.
    let token_out = std::process::Command::new("/bin/busybox")
        .args([
            "wget", "-q", "-O", "-",
            "--header", "X-aws-ec2-metadata-token-ttl-seconds: 21600",
            "--method", "PUT",
            "http://169.254.169.254/latest/api/token",
        ])
        .output()
        .map_err(|e| PlatformError::Metadata(format!("wget PUT token: {e}")))?;

    let token = String::from_utf8_lossy(&token_out.stdout).trim().to_string();
    if token.is_empty() {
        return Ok(ImdsInfo::default());
    }

    let get = |path: &str| -> Option<String> {
        let url = format!("http://169.254.169.254/latest/meta-data/{path}");
        let header = format!("X-aws-ec2-metadata-token: {token}");
        std::process::Command::new("/bin/busybox")
            .args(["wget", "-q", "-O", "-", "--header", &header, &url])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    };

    Ok(ImdsInfo {
        hostname: get("local-hostname"),
        instance_id: get("instance-id"),
        region: get("placement/region"),
    })
}
