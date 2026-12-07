/// Diagnostics controller with hysteresis.
///
/// Runs checks every 60 seconds. A check must fail 2 consecutive times before
/// its status is raised to FAIL; it must pass 2 consecutive times before being
/// cleared back to OK. This prevents flapping on transient errors.
///
/// The latest snapshot is stored in `/run/katana/diagnostics.json` so the
/// GetDiagnostics RPC can read it without running checks on every call.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use katana_gateway::control::{LOADED_MARKER, RUNTIME_DIR};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const HYSTERESIS: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckState {
    pub status: CheckStatus,
    pub message: String,
    pub last_changed_unix: i64,
    /// Consecutive count in the "pending new status" direction.
    pub pending_count: u32,
    /// The candidate status that has been seen `pending_count` times.
    pub pending_status: CheckStatus,
}

impl CheckState {
    fn new() -> Self {
        Self {
            status: CheckStatus::Ok,
            message: "initializing".to_string(),
            last_changed_unix: now_unix(),
            pending_count: 0,
            pending_status: CheckStatus::Ok,
        }
    }

    /// Feed a new raw result. Returns true if the committed status changed.
    fn feed(&mut self, new_status: CheckStatus, new_message: String) -> bool {
        if new_status == self.status {
            // Consistent with committed status — reset pending counter.
            self.pending_count = 0;
            self.pending_status = new_status;
            self.message = new_message;
            return false;
        }
        if new_status == self.pending_status {
            self.pending_count += 1;
        } else {
            self.pending_status = new_status;
            self.pending_count = 1;
        }
        if self.pending_count >= HYSTERESIS {
            // Commit the new status.
            self.status = self.pending_status.clone();
            self.message = new_message;
            self.last_changed_unix = now_unix();
            self.pending_count = 0;
            true
        } else {
            false
        }
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Spawn the background diagnostics controller.
pub fn spawn(pki_dir: PathBuf) {
    tokio::spawn(async move {
        info!(
            "diagnostics controller started (interval={}s, hysteresis={})",
            CHECK_INTERVAL.as_secs(),
            HYSTERESIS
        );
        let mut states: HashMap<String, CheckState> = HashMap::new();
        let mut interval = tokio::time::interval(CHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            let pki = pki_dir.clone();
            let results = tokio::task::spawn_blocking(move || run_all_checks(&pki))
                .await
                .unwrap_or_default();

            for (name, new_status, message) in results {
                let state = states.entry(name.clone()).or_insert_with(CheckState::new);
                let changed = state.feed(new_status, message);
                if changed {
                    warn!(check = %name, status = ?state.status, message = %state.message, "diagnostics: check status changed");
                }
            }

            // Write snapshot to disk for GetDiagnostics RPC.
            if let Ok(json) = serde_json::to_string(&states) {
                let _ = std::fs::write("/run/katana/diagnostics.json", json);
            }
        }
    });
}

/// Load the cached diagnostics snapshot from disk.
pub fn load_snapshot() -> HashMap<String, CheckState> {
    std::fs::read_to_string("/run/katana/diagnostics.json")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

// ── Individual checks ─────────────────────────────────────────────────────────

fn run_all_checks(pki_dir: &Path) -> Vec<(String, CheckStatus, String)> {
    let maintenance = std::path::Path::new("/run/katana/maintenance").exists();
    let cert_pki_dir = maintenance_cert_dir(pki_dir, maintenance);
    let mut checks = vec![
        check_cert_expiry(&cert_pki_dir),
        check_disk_usage("/var/lib/katana"),
        check_disk_usage("/run"),
    ];
    if !maintenance {
        checks.push(check_gateway_loaded(Path::new(RUNTIME_DIR)));
    }
    checks.extend(check_services(maintenance));
    checks
}

fn maintenance_cert_dir(pki_dir: &Path, maintenance: bool) -> std::path::PathBuf {
    if maintenance {
        if let Ok(path) = std::env::var("KATANA_PKI_DIR") {
            return path.into();
        }
    }
    pki_dir.to_path_buf()
}

fn check_cert_expiry(pki_dir: &Path) -> (String, CheckStatus, String) {
    let cert_path = pki_dir.join("server.crt");
    let name = "cert-expiry".to_string();
    let Ok(meta) = std::fs::metadata(&cert_path) else {
        return (name, CheckStatus::Warn, "cert file not found".to_string());
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let age_days = (now_unix() - mtime) / 86400;
    if age_days > 89 {
        (
            name,
            CheckStatus::Fail,
            format!("cert is {age_days} days old — may be expired"),
        )
    } else if age_days > 80 {
        (
            name,
            CheckStatus::Warn,
            format!("cert is {age_days} days old — renew soon"),
        )
    } else {
        (name, CheckStatus::Ok, format!("cert age: {age_days} days"))
    }
}

pub(crate) fn check_gateway_loaded(run_dir: &Path) -> (String, CheckStatus, String) {
    let name = "ebpf-gateway".to_string();
    if run_dir.join(LOADED_MARKER).is_file() {
        (name, CheckStatus::Ok, "eBPF gateway loaded".to_string())
    } else {
        (
            name,
            CheckStatus::Warn,
            "eBPF gateway not loaded (flag absent)".to_string(),
        )
    }
}

fn check_services(maintenance: bool) -> Vec<(String, CheckStatus, String)> {
    let content = std::fs::read_to_string("/run/katana/service-status.json").unwrap_or_default();
    let Ok(entries): Result<Vec<serde_json::Value>, _> = serde_json::from_str(&content) else {
        return vec![];
    };
    let critical: &[&str] = if maintenance {
        &["katana-api", "containerd"]
    } else {
        &["katana-api", "katana-gateway", "containerd"]
    };
    critical
        .iter()
        .map(|svc| {
            let state = entries
                .iter()
                .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some(*svc))
                .and_then(|v| v.get("state"))
                .and_then(|s| s.as_str())
                .unwrap_or("unknown");
            let status = if state == "running" {
                CheckStatus::Ok
            } else if state == "pending" {
                CheckStatus::Warn
            } else {
                CheckStatus::Fail
            };
            (format!("service-{svc}"), status, format!("state={state}"))
        })
        .collect()
}

fn check_disk_usage(path: &str) -> (String, CheckStatus, String) {
    let name = format!("disk-{}", path.trim_start_matches('/').replace('/', "-"));
    match nix::sys::statvfs::statvfs(path) {
        Ok(stat) => {
            let total = stat.blocks() * stat.block_size();
            let free = stat.blocks_free() * stat.block_size();
            if total == 0 {
                return (
                    name,
                    CheckStatus::Warn,
                    "cannot determine disk size".to_string(),
                );
            }
            let used_pct = ((total - free) * 100 / total) as u32;
            if used_pct >= 95 {
                (name, CheckStatus::Fail, format!("{path}: {used_pct}% full"))
            } else if used_pct >= 85 {
                (name, CheckStatus::Warn, format!("{path}: {used_pct}% full"))
            } else {
                (name, CheckStatus::Ok, format!("{path}: {used_pct}% used"))
            }
        }
        Err(_) => (
            name,
            CheckStatus::Warn,
            format!("{path}: statvfs failed (not mounted?)"),
        ),
    }
}

#[cfg(test)]
mod tests;
