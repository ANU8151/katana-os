use std::collections::HashMap;

use crate::metadata_http;
use crate::qemu::{configure_dhcp, hostname};
use crate::{Platform, PlatformError, PlatformInfo};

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
        let info = tokio::time::timeout(std::time::Duration::from_secs(5), fetch_imds_info())
            .await
            .unwrap_or_else(|_| {
                tracing::warn!("AWS IMDS fetch timed out — running without instance metadata");
                Ok(ImdsInfo::default())
            })?;

        let mut labels = HashMap::new();
        labels.insert("katana.io/platform".to_string(), "aws".to_string());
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
            platform: "aws".to_string(),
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
struct ImdsInfo {
    hostname: Option<String>,
    instance_id: Option<String>,
    region: Option<String>,
    zone: Option<String>,
    instance_type: Option<String>,
    userdata: Option<String>,
}

async fn fetch_imds_info() -> Result<ImdsInfo, PlatformError> {
    let Some(token) = metadata_http::put(
        "/latest/api/token",
        &[("X-aws-ec2-metadata-token-ttl-seconds", "21600")],
    )?
    else {
        return Ok(ImdsInfo::default());
    };

    let get = |path: &str| -> Option<String> {
        metadata_http::get(
            &format!("/latest/meta-data/{path}"),
            &[("X-aws-ec2-metadata-token", &token)],
        )
        .ok()
        .flatten()
    };

    // Userdata is at a different path (not under meta-data/).
    let userdata = metadata_http::get("/latest/user-data", &[("X-aws-ec2-metadata-token", &token)])
        .ok()
        .flatten();

    Ok(ImdsInfo {
        hostname: get("local-hostname"),
        instance_id: get("instance-id"),
        region: get("placement/region"),
        zone: get("placement/availability-zone"),
        instance_type: get("instance-type"),
        userdata,
    })
}
