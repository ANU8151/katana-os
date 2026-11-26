use serde::{Deserialize, Serialize};

pub const SERVICE_LOG_DIRS: [&str; 2] = ["/var/log/katana/services", "/run/katana/service-logs"];

#[derive(Serialize, Deserialize)]
pub struct ServiceLogLine {
    pub timestamp_ns: u64,
    pub level: String,
    pub message: String,
}
