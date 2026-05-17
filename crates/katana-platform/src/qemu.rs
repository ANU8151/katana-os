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
        labels.insert("katana.io/platform".to_string(), "qemu".to_string());
        Ok(PlatformInfo {
            platform: "qemu".to_string(),
            hostname: hostname()?,
            kvm_available: crate::kvm_available(),
            instance_id: None,
            region: None,
            zone: None,
            instance_type: None,
            userdata: None,
            labels,
        })
    }
}

/// Read a kernel cmdline parameter value by prefix.
///
/// Returns `Some(value)` for the first token matching `prefix=value`.
fn cmdline_param(prefix: &str) -> Option<String> {
    std::fs::read_to_string("/proc/cmdline")
        .ok()?
        .split_whitespace()
        .find_map(|t| t.strip_prefix(prefix).map(str::to_string))
}

/// Configure a static IP address from kernel cmdline parameters.
///
/// Reads:
///   `katana.network.ip=<CIDR>`   — e.g. `192.168.1.10/24` (required)
///   `katana.network.gw=<IP>`     — default gateway (optional)
///   `katana.network.dns=<IP>`    — DNS server, written to /etc/resolv.conf (optional)
///
/// Returns `true` if at least the IP was configured.
fn configure_static_ip(iface: &str) -> bool {
    let Some(ip_cidr) = cmdline_param("katana.network.ip=") else {
        return false;
    };
    let gw = cmdline_param("katana.network.gw=");
    let dns = cmdline_param("katana.network.dns=");

    // Bring interface up. Retry because virtio-net may not be ready immediately
    // after the PCI probe — the driver needs a moment to complete initialization.
    let mut up = false;
    for attempt in 0..20u32 {
        match std::process::Command::new("/bin/ip")
            .args(["link", "set", iface, "up"])
            .status()
        {
            Ok(s) if s.success() => {
                up = true;
                if attempt > 0 {
                    tracing::info!(iface, attempt, "interface up after retry");
                }
                break;
            }
            Ok(s) => {
                tracing::debug!(iface, attempt, code = %s, "ip link set up failed, retrying");
            }
            Err(e) => {
                tracing::warn!(iface, error = %e, "ip command not found");
                return false;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    if !up {
        tracing::warn!(
            iface,
            "failed to bring interface up after 20 attempts — interface may be DOWN"
        );
    }

    // Assign IP address.
    let status = std::process::Command::new("/bin/ip")
        .args(["addr", "add", &ip_cidr, "dev", iface])
        .status();
    match status {
        Ok(s) if s.success() => tracing::info!(iface, ip = %ip_cidr, "static IP configured"),
        Ok(s) => {
            tracing::warn!(iface, ip = %ip_cidr, code = %s, "static IP: ip addr add failed");
            return false;
        }
        Err(e) => {
            tracing::warn!(iface, error = %e, "static IP: ip command not found");
            return false;
        }
    }

    // Default route.
    if let Some(ref gw_ip) = gw {
        let _ = std::process::Command::new("/bin/ip")
            .args(["route", "add", "default", "via", gw_ip])
            .status();
        tracing::info!(gateway = %gw_ip, "static route configured");
    }

    // Write DNS to resolv.conf.
    if let Some(ref dns_ip) = dns {
        let _ = std::fs::write("/etc/resolv.conf", format!("nameserver {dns_ip}\n"));
        tracing::info!(dns = %dns_ip, "static DNS configured");
    }

    true
}

/// Bring up all non-loopback Ethernet interfaces via busybox udhcpc.
///
/// If static IP params (`katana.network.ip=`) are present in the kernel cmdline,
/// configures static IP instead of DHCP. Each DHCP attempt has a 15-second
/// timeout via `busybox timeout`. Tries every interface before giving up.
pub(crate) fn configure_dhcp() -> Result<(), PlatformError> {
    // Bring up the loopback interface first.  Without this, services that bind
    // to 127.0.0.1 or ::1 are unreachable even after DHCP assigns a real IP,
    // and health checks connecting to [::1]:50051 always time out.
    let _ = std::process::Command::new("/bin/ip")
        .args(["link", "set", "lo", "up"])
        .status();

    // Check for static IP configuration first.
    if cmdline_param("katana.network.ip=").is_some() {
        let entries = std::fs::read_dir("/sys/class/net")
            .map_err(|e| PlatformError::Network(format!("cannot read /sys/class/net: {e}")))?;
        let mut ifaces: Vec<String> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "lo")
            .filter(|name| {
                std::fs::read_to_string(format!("/sys/class/net/{name}/type"))
                    .map(|t| t.trim() == "1")
                    .unwrap_or(false)
            })
            .collect();
        ifaces.sort();

        if let Some(iface) = ifaces.first() {
            tracing::info!(iface, "using static IP from kernel cmdline");
            configure_static_ip(iface);
        } else {
            tracing::warn!("static IP configured but no Ethernet interface found");
        }
        return Ok(());
    }

    let entries = std::fs::read_dir("/sys/class/net")
        .map_err(|e| PlatformError::Network(format!("cannot read /sys/class/net: {e}")))?;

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
        // Bring interface up; skip if the driver rejects it (EADDRNOTAVAIL from
        // ndo_open() means the interface is unusable — running udhcpc on it causes
        // an infinite "sendto: Network is down, reopening socket" loop that blocks boot).
        let up = std::process::Command::new("/bin/ip")
            .args(["link", "set", iface.as_str(), "up"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !up {
            tracing::warn!(
                iface,
                "ip link set up failed — skipping DHCP on this interface"
            );
            continue;
        }

        // Wait for the NIC to reach LOWER_UP / operstate "up" before sending DHCP.
        // virtio-net needs a moment to negotiate with the backend after the driver
        // calls open(); if we send a DHCP discover before that, sendto() silently
        // drops the frame and udhcpc exits with "no lease" having never transmitted.
        let mut carrier = false;
        for _ in 0..20u32 {
            if std::fs::read_to_string(format!("/sys/class/net/{iface}/operstate"))
                .map(|s| matches!(s.trim(), "up" | "unknown"))
                .unwrap_or(false)
            {
                carrier = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        if !carrier {
            tracing::warn!(
                iface,
                "interface did not reach operstate=up after 3s — attempting DHCP anyway"
            );
        }

        // -n : exit if no lease obtained
        // -q : quit after lease
        // -T 4 -t 4 : 4s per attempt, 4 attempts = 16s max (udhcpc exits 1 on timeout,
        //              unlike `busybox timeout` which exits 0 on SIGTERM)
        // -s : script to configure IP/route
        let status = std::process::Command::new("/bin/busybox")
            .args([
                "udhcpc",
                "-n",
                "-q",
                "-T",
                "4",
                "-t",
                "4",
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
