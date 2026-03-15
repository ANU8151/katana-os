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
        Ok(PlatformInfo {
            platform: "qemu".to_string(),
            hostname: hostname()?,
            instance_id: None,
            region: None,
        })
    }
}

/// Bring up the first non-loopback Ethernet interface via busybox udhcpc.
///
/// Mirrors the logic previously in `ironkata-init::setup_network()`.
pub(crate) fn configure_dhcp() -> Result<(), PlatformError> {
    let entries = std::fs::read_dir("/sys/class/net").map_err(|e| {
        PlatformError::Network(format!("cannot read /sys/class/net: {e}"))
    })?;

    for entry in entries.flatten() {
        let iface = entry.file_name().to_string_lossy().into_owned();
        if iface == "lo" {
            continue;
        }

        // Only handle real Ethernet / virtio NICs (ARPHRD_ETHER = 1).
        let dev_type_path = entry.path().join("type");
        if let Ok(dev_type) = std::fs::read_to_string(&dev_type_path) {
            if dev_type.trim() != "1" {
                continue;
            }
        }

        // Bring interface up.
        let up = std::process::Command::new("/bin/ip")
            .args(["link", "set", &iface, "up"])
            .status();
        match up {
            Ok(s) if s.success() => tracing::info!(iface, "network interface up"),
            Ok(s) => tracing::warn!(iface, code = %s, "ip link set up returned non-zero"),
            Err(e) => tracing::warn!(iface, error = %e, "ip link set up failed"),
        }

        // Request DHCP lease (-n = fail if no lease, -q = quit after lease).
        match std::process::Command::new("/bin/busybox")
            .args(["udhcpc", "-n", "-q", "-i", &iface])
            .status()
        {
            Ok(s) if s.success() => tracing::info!(iface, "DHCP lease obtained"),
            Ok(s) => tracing::warn!(iface, code = %s, "udhcpc returned non-zero"),
            Err(e) => tracing::warn!(iface, error = %e, "udhcpc failed"),
        }

        return Ok(());
    }

    tracing::warn!("no suitable Ethernet interface found for DHCP");
    Ok(()) // Not fatal — boot continues in headless/offline mode.
}

pub(crate) fn hostname() -> Result<String, PlatformError> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .map_err(|e| PlatformError::Network(format!("cannot read hostname: {e}")))
}
