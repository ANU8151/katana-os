use std::ffi::OsString;
use std::sync::Arc;

use tokio::sync::RwLock;

/// Machine lifecycle stage.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum MachineStage {
    Booting,
    Running,
    Maintenance,
    Rebooting,
}

impl std::fmt::Display for MachineStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Booting => write!(f, "Booting"),
            Self::Running => write!(f, "Running"),
            Self::Maintenance => write!(f, "Maintenance"),
            Self::Rebooting => write!(f, "Rebooting"),
        }
    }
}

/// Snapshot of system information — refreshed in a background task.
#[derive(Debug, Clone)]
pub struct SystemInfoData {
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
    pub connectivity: bool,
    pub secure_boot: bool,
    pub stage: MachineStage,
    pub process_count: usize,
}

impl Default for SystemInfoData {
    fn default() -> Self {
        Self {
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
            connectivity: false,
            secure_boot: false,
            stage: MachineStage::Booting,
            process_count: 0,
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

    /// Read current snapshot (cheap — just acquires read lock).
    #[allow(dead_code)]
    pub async fn read(&self) -> SystemInfoData {
        self.data.read().await.clone()
    }

    /// Read current snapshot synchronously for use in draw() via try_read.
    pub fn read_blocking(&self) -> SystemInfoData {
        match self.data.try_read() {
            Ok(guard) => guard.clone(),
            Err(_) => SystemInfoData::default(),
        }
    }

    async fn refresh_loop(&self) {
        // Keep previous CPU jiffies for delta calculation.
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

            let ip_address = read_ip_address().await;
            let gateway = read_gateway().await;
            let connectivity = check_connectivity().await;
            let secure_boot = check_secure_boot().await;
            let process_count = count_processes().await;

            let data = SystemInfoData {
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
                connectivity,
                secure_boot,
                process_count,
                stage: MachineStage::Running,
            };

            {
                let mut guard = self.data.write().await;
                *guard = data;
            }

            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }
}

// ── /proc readers ────────────────────────────────────────────────────────────

async fn read_file(path: &str) -> String {
    tokio::fs::read_to_string(path).await.unwrap_or_default()
}

async fn read_machine_id() -> String {
    read_file("/etc/machine-id").await.trim().to_string()
}

fn read_hostname() -> String {
    nix::unistd::gethostname()
        .ok()
        .and_then(|s: OsString| s.into_string().ok())
        .unwrap_or_else(|| "unknown".into())
}

async fn read_uptime() -> u64 {
    let content = read_file("/proc/uptime").await;
    content
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .map(|f| f as u64)
        .unwrap_or(0)
}

async fn read_cpu_count() -> usize {
    let content = read_file("/proc/cpuinfo").await;
    content
        .lines()
        .filter(|l| l.starts_with("processor"))
        .count()
        .max(1)
}

async fn read_cpu_freq() -> u64 {
    let content = read_file("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq").await;
    content
        .trim()
        .parse::<u64>()
        .map(|khz| khz / 1000)
        .unwrap_or(0)
}

/// Calculate CPU usage from /proc/stat delta. Returns (usage_pct, cur_idle, cur_total).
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

    // Fields: user nice system idle iowait irq softirq steal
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

/// Read MemTotal and MemAvailable from /proc/meminfo, return (total_gib, used_gib).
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

/// Get first non-loopback IPv4 address from /proc/net/fib_trie.
async fn read_ip_address() -> String {
    let content = read_file("/proc/net/fib_trie").await;
    // Look for /32 host entries that aren't 127.x.x.x
    let mut last_ip = String::new();
    let mut found_host = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("|-- ") || trimmed.starts_with("+-- ") {
            let ip = trimmed
                .trim_start_matches("|-- ")
                .trim_start_matches("+-- ")
                .split('/')
                .next()
                .unwrap_or("")
                .to_string();
            if !ip.starts_with("127.") && !ip.starts_with("0.") {
                last_ip = ip;
            }
            found_host = false;
        } else if trimmed.contains("/32 host") {
            found_host = true;
            if !last_ip.is_empty() {
                return last_ip;
            }
        }
    }

    if found_host && !last_ip.is_empty() {
        return last_ip;
    }

    // Fallback: check /proc/net/if_inet6 for first non-lo interface
    let content6 = read_file("/proc/net/if_inet6").await;
    for line in content6.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 6 && parts[5] != "lo" {
            let hex = parts[0];
            if hex.len() == 32 {
                let formatted: Vec<String> = (0..8)
                    .map(|i| hex[i * 4..(i + 1) * 4].to_string())
                    .collect();
                return formatted.join(":");
            }
        }
    }

    "n/a".into()
}

/// Read default gateway from /proc/net/route.
async fn read_gateway() -> String {
    let content = read_file("/proc/net/route").await;
    for line in content.lines().skip(1) {
        let fields: Vec<&str> = line.split('\t').collect();
        // Destination == 00000000 means default route
        if fields.len() >= 3 && fields[1] == "00000000" {
            let hex = fields[2];
            if let Ok(val) = u32::from_str_radix(hex, 16) {
                let bytes = val.to_le_bytes();
                return format!("{}.{}.{}.{}", bytes[0], bytes[1], bytes[2], bytes[3]);
            }
        }
    }
    "n/a".into()
}

/// TCP connect to 8.8.8.8:53 with 500ms timeout.
async fn check_connectivity() -> bool {
    tokio::time::timeout(
        std::time::Duration::from_millis(500),
        tokio::net::TcpStream::connect("8.8.8.8:53"),
    )
    .await
    .is_ok_and(|r| r.is_ok())
}

/// Check if Secure Boot is enabled via EFI variables.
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
                // EFI variable format: 4 bytes attributes + data. Last byte = 1 means enabled.
                if data.len() >= 5 {
                    return data[4] == 1;
                }
            }
        }
    }

    false
}

/// Count numeric directories in /proc (each is a process).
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
