use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use tokio::sync::RwLock;

use crate::boot_info::BootInfo;

/// Virtualization sub-state read from /run/katana/virt-state (written by katana-runtime).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VirtState {
    /// Direct hardware KVM — bare-metal or full KVM passthrough.
    HardwareAccelerated,
    /// KVM present but nested-virt EINVAL detected; Kata patched to compat mode.
    NestedCompatibility,
    /// KVM unavailable; workloads use native runc isolation.
    RuncFallback,
    /// State file not yet written (runtime not started yet).
    Unknown,
}

impl std::fmt::Display for VirtState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HardwareAccelerated => write!(f, "Active (Hardware Accelerated)"),
            Self::NestedCompatibility => write!(f, "Active (Nested Compatibility Mode)"),
            Self::RuncFallback => write!(f, "Unavailable (Fallback: Native runc)"),
            Self::Unknown => write!(f, "Probing..."),
        }
    }
}

/// Machine lifecycle stage read from /run/katana/boot-phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachineStage {
    Booting,
    Maintenance,
    Installing,
    Installed,
    InstallFailed,
    Running,
    Rebooting,
}

impl std::fmt::Display for MachineStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Booting => write!(f, "Booting"),
            Self::Maintenance => write!(f, "Maintenance"),
            Self::Installing => write!(f, "Installing"),
            Self::Installed => write!(f, "Installed"),
            Self::InstallFailed => write!(f, "Install Failed"),
            Self::Running => write!(f, "Running"),
            Self::Rebooting => write!(f, "Rebooting"),
        }
    }
}

/// Snapshot of system information — refreshed in a background task.
#[derive(Debug, Clone)]
pub struct SystemInfoData {
    pub boot: BootInfo,
    pub uuid: String,
    pub hostname: String,
    pub uptime_secs: u64,
    pub cpu_count: usize,
    pub cpu_freq_mhz: u64,
    pub cpu_usage_pct: f32,
    pub total_ram_gib: f64,
    pub used_ram_gib: f64,
    pub ip_address: String,
    pub gateway: String,
    pub dns_servers: String,
    pub ntp_server: String,
    pub connectivity: bool,
    pub secure_boot: bool,
    pub stage: MachineStage,
    pub process_count: usize,
    pub containerd_healthy: bool,
    pub kata_runtime_healthy: bool,
    pub virt_state: VirtState,
}

impl Default for SystemInfoData {
    fn default() -> Self {
        Self {
            boot: BootInfo::default(),
            uuid: String::new(),
            hostname: String::new(),
            uptime_secs: 0,
            cpu_count: 0,
            cpu_freq_mhz: 0,
            cpu_usage_pct: 0.0,
            total_ram_gib: 0.0,
            used_ram_gib: 0.0,
            ip_address: String::new(),
            gateway: String::new(),
            dns_servers: String::new(),
            ntp_server: String::new(),
            connectivity: false,
            secure_boot: false,
            stage: MachineStage::Booting,
            process_count: 0,
            containerd_healthy: false,
            kata_runtime_healthy: false,
            virt_state: VirtState::Unknown,
        }
    }
}

/// Thread-safe handle to system information.
#[derive(Clone)]
pub struct SystemInfo {
    data: Arc<RwLock<SystemInfoData>>,
}

impl SystemInfo {
    /// Create a new SystemInfo and spawn a background refresh task.
    pub fn new() -> Self {
        let info = Self {
            data: Arc::new(RwLock::new(SystemInfoData::default())),
        };
        let handle = info.clone();
        tokio::spawn(async move {
            handle.refresh_loop().await;
        });
        info
    }

    /// Read current snapshot synchronously for use in draw() via try_read.
    pub fn read_blocking(&self) -> SystemInfoData {
        match self.data.try_read() {
            Ok(guard) => guard.clone(),
            Err(_) => SystemInfoData::default(),
        }
    }

    async fn refresh_loop(&self) {
        let mut prev_idle: u64 = 0;
        let mut prev_total: u64 = 0;

        loop {
            let uuid = read_machine_id().await;
            let hostname = read_hostname();
            let uptime_secs = read_uptime().await;
            let cpu_count = read_cpu_count().await;
            let cpu_freq_mhz = read_cpu_freq().await;
            let (cpu_usage_pct, idle, total) = read_cpu_usage(prev_idle, prev_total).await;
            prev_idle = idle;
            prev_total = total;
            let (total_ram_gib, used_ram_gib) = read_memory().await;
            let (ip_address, gateway) = read_network_addresses().await;
            let dns_servers = read_dns_servers().await;
            let ntp_server = read_ntp_server().await;
            let connectivity = check_connectivity().await;
            let secure_boot = check_secure_boot().await;
            let process_count = count_processes().await;
            let containerd_healthy = check_containerd().await;
            let kata_runtime_healthy = check_executable("/usr/bin/containerd-shim-kata-v2").await;
            let virt_state = read_virt_state().await;
            let stage = read_stage();
            let boot = tokio::task::spawn_blocking(BootInfo::read)
                .await
                .unwrap_or_default();

            let data = SystemInfoData {
                boot,
                uuid,
                hostname,
                uptime_secs,
                cpu_count,
                cpu_freq_mhz,
                cpu_usage_pct,
                total_ram_gib,
                used_ram_gib,
                ip_address,
                gateway,
                dns_servers,
                ntp_server,
                connectivity,
                secure_boot,
                process_count,
                containerd_healthy,
                kata_runtime_healthy,
                virt_state,
                stage,
            };

            *self.data.write().await = data;
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }
}

// ── /proc readers ─────────────────────────────────────────────────────────────

async fn read_virt_state() -> VirtState {
    match tokio::fs::read_to_string("/run/katana/virt-state").await {
        Ok(s) => match s.trim() {
            "hardware-accelerated" => VirtState::HardwareAccelerated,
            "nested-compatibility" => VirtState::NestedCompatibility,
            "runc-fallback" => VirtState::RuncFallback,
            _ => VirtState::Unknown,
        },
        Err(_) => VirtState::Unknown,
    }
}

async fn read_file(path: &str) -> String {
    tokio::fs::read_to_string(path).await.unwrap_or_default()
}

async fn read_machine_id() -> String {
    // Prefer the hardware UUID from SMBIOS/DMI — globally unique and survives OS reinstall.
    let dmi_raw = read_file("/sys/class/dmi/id/product_uuid").await;
    let dmi = dmi_raw.trim();
    let dmi_lc = dmi.to_lowercase();
    if !dmi.is_empty()
        && dmi_lc != "not settable"
        && !dmi_lc.starts_with("to be filled")
        && dmi != "00000000-0000-0000-0000-000000000000"
    {
        return dmi.to_string();
    }
    // Fallback: /etc/machine-id → /run/katana/machine-id (tmpfs symlink written by katana-init).
    read_file("/etc/machine-id").await.trim().to_string()
}

async fn read_dns_servers() -> String {
    let content = read_file("/etc/resolv.conf").await;
    let servers: Vec<&str> = content
        .lines()
        .filter_map(|l| l.strip_prefix("nameserver "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if servers.is_empty() {
        "n/a".into()
    } else {
        servers.join(", ")
    }
}

async fn read_ntp_server() -> String {
    if let Ok(config) = tokio::fs::read_to_string("/run/katana/ntpd.conf").await {
        if let Some(server) = config
            .lines()
            .find_map(|line| line.strip_prefix("server ")?.split_whitespace().next())
        {
            return server.to_string();
        }
    }
    // DhcpController writes DHCP option 42 (NTP) to /run/katana/ntp.conf as
    // "server <hostname>" lines (ntpd-compatible format).
    if let Ok(content) = tokio::fs::read_to_string("/run/katana/ntp.conf").await {
        if let Some(server) = content
            .lines()
            .filter_map(|l| l.strip_prefix("server "))
            .map(str::trim)
            .find(|s| !s.is_empty())
        {
            return server.to_string();
        }
    }
    // Return "n/a" when no NTP server was provided — no hardcoded public fallback.
    // The dashboard renders "n/a" in dim when this is empty.
    "n/a".into()
}

fn read_hostname() -> String {
    nix::unistd::gethostname()
        .ok()
        .and_then(|s: OsString| s.into_string().ok())
        .unwrap_or_else(|| "unknown".into())
}

fn read_stage() -> MachineStage {
    // Sequencer writes "Maintenance", "Running", etc. (title-case).
    // Compare case-insensitively so the dashboard always reflects reality.
    let phase = std::fs::read_to_string("/run/katana/boot-phase")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    match phase.as_str() {
        "maintenance" => MachineStage::Maintenance,
        "install" | "installing" => MachineStage::Installing,
        "installed" => MachineStage::Installed,
        "installfailed" | "install failed" => MachineStage::InstallFailed,
        "running" => MachineStage::Running,
        "shutdown" | "rebooting" => MachineStage::Rebooting,
        _ => MachineStage::Booting,
    }
}

async fn read_uptime() -> u64 {
    read_file("/proc/uptime")
        .await
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .map(|f| f as u64)
        .unwrap_or(0)
}

async fn read_cpu_count() -> usize {
    read_file("/proc/cpuinfo")
        .await
        .lines()
        .filter(|l| l.starts_with("processor"))
        .count()
        .max(1)
}

async fn read_cpu_freq() -> u64 {
    read_file("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq")
        .await
        .trim()
        .parse::<u64>()
        .map(|khz| khz / 1000)
        .unwrap_or(0)
}

async fn read_cpu_usage(prev_idle: u64, prev_total: u64) -> (f32, u64, u64) {
    let content = read_file("/proc/stat").await;
    let Some(cpu_line) = content.lines().find(|l| l.starts_with("cpu ")) else {
        return (0.0, prev_idle, prev_total);
    };

    let vals: Vec<u64> = cpu_line
        .split_whitespace()
        .skip(1)
        .filter_map(|s| s.parse().ok())
        .collect();

    if vals.len() < 4 {
        return (0.0, prev_idle, prev_total);
    }

    let idle = vals.get(3).copied().unwrap_or(0) + vals.get(4).copied().unwrap_or(0);
    let total: u64 = vals.iter().sum();

    if prev_total == 0 {
        return (0.0, idle, total);
    }

    let d_total = total.saturating_sub(prev_total);
    let d_idle = idle.saturating_sub(prev_idle);
    let usage = if d_total > 0 {
        ((d_total - d_idle) as f32 / d_total as f32) * 100.0
    } else {
        0.0
    };

    (usage, idle, total)
}

async fn read_memory() -> (f64, f64) {
    let content = read_file("/proc/meminfo").await;
    let mut total_kb: u64 = 0;
    let mut available_kb: u64 = 0;

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = parse_meminfo_kb(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            available_kb = parse_meminfo_kb(rest);
        }
    }

    let total_gib = total_kb as f64 / (1024.0 * 1024.0);
    let used_gib = (total_kb.saturating_sub(available_kb)) as f64 / (1024.0 * 1024.0);
    (total_gib, used_gib)
}

fn parse_meminfo_kb(s: &str) -> u64 {
    s.trim().trim_end_matches("kB").trim().parse().unwrap_or(0)
}

async fn read_network_addresses() -> (String, String) {
    let routes = read_file("/proc/net/route").await;
    let addresses: Vec<_> = nix::ifaddrs::getifaddrs()
        .into_iter()
        .flatten()
        .filter_map(|interface| {
            use nix::net::if_::InterfaceFlags;
            if !interface.flags.contains(InterfaceFlags::IFF_UP)
                || interface.flags.contains(InterfaceFlags::IFF_LOOPBACK)
            {
                return None;
            }
            let addr = interface.address?;
            let ip = addr
                .as_sockaddr_in()
                .map(|addr| IpAddr::V4(addr.ip()))
                .or_else(|| addr.as_sockaddr_in6().map(|addr| IpAddr::V6(addr.ip())))?;
            Some((interface.interface_name, ip))
        })
        .collect();
    select_network_addresses(&routes, &addresses)
}

fn default_route(routes: &str) -> Option<(&str, Ipv4Addr)> {
    routes
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() < 8 || fields[1] != "00000000" || fields[7] != "00000000" {
                return None;
            }
            let flags = u32::from_str_radix(fields[3], 16).ok()?;
            if flags & 1 == 0 {
                return None;
            }
            let gateway = Ipv4Addr::from(u32::from_str_radix(fields[2], 16).ok()?.to_le_bytes());
            let metric = fields[6].parse::<u32>().ok()?;
            Some((metric, fields[0], gateway))
        })
        .min_by_key(|(metric, _, _)| *metric)
        .map(|(_, interface, gateway)| (interface, gateway))
}

fn fallback_interface(name: &str) -> bool {
    name != "lo"
        && ![
            "veth", "br-", "cni", "docker", "wg", "virbr", "vxlan", "tun", "tap", "dummy",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        && !name
            .strip_prefix("ktb")
            .or_else(|| name.strip_prefix("ktw"))
            .is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        && !std::path::Path::new("/sys/class/net")
            .join(name)
            .join("bridge")
            .is_dir()
}

fn select_network_addresses(routes: &str, addresses: &[(String, IpAddr)]) -> (String, String) {
    let route = default_route(routes);
    let interface_ip = route.and_then(|(name, _)| {
        addresses.iter().find(|(interface, ip)| {
            interface == name && ip.is_ipv4() && !ip.is_loopback() && !ip.is_unspecified()
        })
    });
    let eligible = |(name, ip): &&(String, IpAddr)| {
        fallback_interface(name) && !ip.is_loopback() && !ip.is_unspecified()
    };
    let ip = interface_ip
        .or_else(|| {
            addresses
                .iter()
                .filter(eligible)
                .find(|(_, ip)| ip.is_ipv4())
        })
        .or_else(|| addresses.iter().find(eligible))
        .map(|(_, ip)| ip.to_string())
        .unwrap_or_else(|| "n/a".into());
    let gateway = route
        .map(|(_, gateway)| gateway.to_string())
        .unwrap_or_else(|| "n/a".into());
    (ip, gateway)
}

async fn check_connectivity() -> bool {
    tokio::fs::try_exists("/run/katana/network/connectivity-connected")
        .await
        .unwrap_or(false)
}

async fn check_secure_boot() -> bool {
    let mut entries = match tokio::fs::read_dir("/sys/firmware/efi/efivars").await {
        Ok(e) => e,
        Err(_) => return false,
    };

    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with("SecureBoot-") {
            if let Ok(data) = tokio::fs::read(entry.path()).await {
                if data.len() >= 5 {
                    return data[4] == 1;
                }
            }
        }
    }

    false
}

async fn check_containerd() -> bool {
    const SOCK: &str = "/run/containerd/containerd.sock";
    if tokio::time::timeout(
        std::time::Duration::from_millis(300),
        tokio::net::UnixStream::connect(SOCK),
    )
    .await
    .is_ok_and(|r| r.is_ok())
    {
        return true;
    }

    process_running("containerd").await
}

async fn check_executable(path: &str) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

async fn process_running(name: &str) -> bool {
    let mut entries = match tokio::fs::read_dir("/proc").await {
        Ok(e) => e,
        Err(_) => return false,
    };

    while let Ok(Some(entry)) = entries.next_entry().await {
        if !entry
            .file_name()
            .to_string_lossy()
            .chars()
            .all(|c| c.is_ascii_digit())
        {
            continue;
        }
        let comm = entry.path().join("comm");
        if let Ok(content) = tokio::fs::read_to_string(comm).await {
            if content.trim() == name {
                return true;
            }
        }
    }

    false
}

async fn count_processes() -> usize {
    let mut count = 0;
    let mut entries = match tokio::fs::read_dir("/proc").await {
        Ok(e) => e,
        Err(_) => return 0,
    };

    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry
            .file_name()
            .to_string_lossy()
            .chars()
            .all(|c| c.is_ascii_digit())
        {
            count += 1;
        }
    }

    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_ipv4_and_gateway_come_from_preferred_default_route() {
        let routes = "Iface Destination Gateway Flags RefCnt Use Metric Mask\neth1 00000000 0100000A 0003 0 0 200 00000000\neth0 00000000 01901CAC 0003 0 0 100 00000000\neth2 00000000 0100000A 0000 0 0 1 00000000\n";
        let addresses = [
            ("ktb3e8".into(), "10.100.0.1".parse().unwrap()),
            ("eth1".into(), "10.0.0.2".parse().unwrap()),
            ("eth0".into(), "172.28.154.16".parse().unwrap()),
        ];
        assert_eq!(
            select_network_addresses(routes, &addresses),
            ("172.28.154.16".into(), "172.28.144.1".into())
        );
    }

    #[test]
    fn primary_ipv4_fallback_excludes_internal_interfaces() {
        let addresses = [
            "lo",
            "ktb3e8",
            "ktw012345abcdef",
            "veth0",
            "br-test",
            "cni0",
            "docker0",
            "wg0",
            "vxlan1000",
            "eth0",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            (
                name.to_owned(),
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, index as u8 + 1)),
            )
        })
        .collect::<Vec<_>>();
        assert_eq!(
            select_network_addresses("", &addresses),
            ("10.0.0.10".into(), "n/a".into())
        );
    }

    #[test]
    fn explicitly_routed_bridge_can_be_the_primary_interface() {
        let routes = "Iface Destination Gateway Flags RefCnt Use Metric Mask\nbr-uplink 00000000 0100000A 0003 0 0 100 00000000\n";
        let addresses = [("br-uplink".into(), "10.0.0.2".parse().unwrap())];
        assert_eq!(
            select_network_addresses(routes, &addresses),
            ("10.0.0.2".into(), "10.0.0.1".into())
        );
    }
}
