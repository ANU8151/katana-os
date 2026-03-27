//! Security controllers (Talos-style).
//!
//! - [`SecureBootController`] — detects Secure Boot and TPM status.
//! - [`SecurityStateController`] — aggregates overall node security posture.

mod secureboot;
mod state;

pub use secureboot::SecureBootController;
pub use state::SecurityStateController;

use serde::{Deserialize, Serialize};

pub const RES_SECURE_BOOT: &str = "SecureBoot";
pub const RES_SECURITY_STATE: &str = "SecurityState";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecureBootSpec {
    pub secure_boot_enabled: bool,
    pub setup_mode: bool,
    pub tpm_present: bool,
    pub tpm_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityStateSpec {
    pub secure_boot: bool,
    pub tpm_present: bool,
    pub dm_verity_active: bool,
    pub firewall_enabled: bool,
    pub kernel_lockdown: String,
    pub apparmor_loaded: bool,
    pub selinux_enforcing: bool,
    pub score: u32,
    pub max_score: u32,
}
