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
        labels.insert("ironkata.io/platform".to_string(), "qemu".to_string());
        Ok(PlatformInfo {
            platform: "qemu".to_string(),
            hostname: hostname()?,
            instance_id: None,
            region: None,
            zone: None,
            instance_type: None,
            userdata: None,
            labels,
        })
    }
}

/// Bring up all non-loopback Ethernet interfaces via busybox udhcpc.
///
/// Tries every interface until one obtains a DHCP lease. On real hardware
/// there may be multiple NICs; we must not stop after the first attempt.
pub(crate) fn configure_dhcp() -> Result<(), PlatformError> {
    let entries = std::fs::read_dir("/sys/class/net").map_err(|e| {
        PlatformError::Network(format!("cannot read /sys/class/net: {e}"))
    })?;

    let mut ifaces: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name != "lo")
        .filter(|name| {
            // Only real Ethernet / virtio NICs (ARPHRD_ETHER = 1).
            std::fs::read_to_string(format!("/sys/class/net/{name}/type"))
                .map(|t| t.trim() == "1")
                .unwrap_or(false)
        })
        .collect();

    ifaces.sort(); // deterministic order

    for iface in &ifaces {
        // Bring interface up.
        let _ = std::process::Command::new("/bin/ip")
            .args(["link", "set", iface.as_str(), "up"])
            .status();

        // Request DHCP lease.
        // -n : exit if no lease obtained
        // -q : quit after lease
        // -s : script to configure IP/route (must be explicit — busybox
        //      compiled-in path may differ from what the rootfs provides)
        let status = std::process::Command::new("/bin/busybox")
            .args([
                "udhcpc",
                "-n",
                "-q",
                "-i",
                iface.as_str(),
                "-s",
                "/etc/udhcpc/default.script",
            ])
            .status();

        match status {
            Ok(s) if s.success() => {
                tracing::info!(iface, "DHCP lease obtained");
                return Ok(());
            }
            Ok(s) => tracing::warn!(iface, code = %s, "udhcpc: no lease on this interface"),
            Err(e) => tracing::warn!(iface, error = %e, "udhcpc failed to run"),
        }
    }

    tracing::warn!("no suitable Ethernet interface obtained a DHCP lease");
    Ok(()) // Not fatal — boot continues in headless/offline mode.
}

pub(crate) fn hostname() -> Result<String, PlatformError> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .map_err(|e| PlatformError::Network(format!("cannot read hostname: {e}")))
}
