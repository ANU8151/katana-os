//! SecurityStateController — aggregates overall node security posture.
//!
//! Computes a security score based on: Secure Boot, TPM, dm-verity,
//! firewall, kernel lockdown, LSM (AppArmor/SELinux).

use async_trait::async_trait;
use std::sync::Arc;
use tracing::debug;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{SecureBootSpec, SecurityStateSpec, RES_SECURE_BOOT, RES_SECURITY_STATE};

pub struct SecurityStateController {
    store: Arc<ResourceStore>,
}

impl SecurityStateController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn is_dm_verity_active() -> bool {
    // Check if any dm-verity target is active.
    std::fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .contains("dm-")
        && std::path::Path::new("/sys/block/dm-0").exists()
}

fn read_kernel_lockdown() -> String {
    std::fs::read_to_string("/sys/kernel/security/lockdown")
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn is_apparmor_loaded() -> bool {
    std::path::Path::new("/sys/kernel/security/apparmor").exists()
}

fn is_selinux_enforcing() -> bool {
    std::fs::read_to_string("/sys/fs/selinux/enforce")
        .ok()
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

fn is_firewall_active() -> bool {
    std::process::Command::new("nft")
        .args(["list", "ruleset"])
        .output()
        .ok()
        .map(|o| o.status.success() && !o.stdout.is_empty())
        .unwrap_or(false)
}

#[async_trait]
impl Controller for SecurityStateController {
    fn name(&self) -> &'static str {
        "security.state"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &[RES_SECURE_BOOT]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_SECURITY_STATE]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let sb = self
            .store
            .get_typed::<SecureBootSpec>(&ResourceKey::global(RES_SECURE_BOOT, "system"))
            .await;

        let secure_boot = sb.as_ref().map(|s| s.secure_boot_enabled).unwrap_or(false);
        let tpm_present = sb.as_ref().map(|s| s.tpm_present).unwrap_or(false);
        let dm_verity_active = is_dm_verity_active();
        let firewall_enabled = is_firewall_active();
        let kernel_lockdown = read_kernel_lockdown();
        let apparmor_loaded = is_apparmor_loaded();
        let selinux_enforcing = is_selinux_enforcing();

        // Compute security score (max 7 points).
        let max_score = 7u32;
        let mut score = 0u32;
        if secure_boot {
            score += 1;
        }
        if tpm_present {
            score += 1;
        }
        if dm_verity_active {
            score += 1;
        }
        if firewall_enabled {
            score += 1;
        }
        if kernel_lockdown.contains("[integrity]") || kernel_lockdown.contains("[confidentiality]")
        {
            score += 1;
        }
        if apparmor_loaded {
            score += 1;
        }
        if selinux_enforcing {
            score += 1;
        }

        let spec = SecurityStateSpec {
            secure_boot,
            tpm_present,
            dm_verity_active,
            firewall_enabled,
            kernel_lockdown,
            apparmor_loaded,
            selinux_enforcing,
            score,
            max_score,
        };

        debug!(
            controller = "security.state",
            score, max_score, "security state"
        );

        let phase = format!("{score}/{max_score}");
        let _ = self
            .store
            .put_typed(
                ResourceKey::global(RES_SECURITY_STATE, "current"),
                &phase,
                &spec,
            )
            .await;

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)))
    }
}
