//! SecureBootController — detects Secure Boot and TPM state.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::info;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{SecureBootSpec, RES_SECURE_BOOT};

pub struct SecureBootController {
    store: Arc<ResourceStore>,
}

impl SecureBootController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn read_efi_var(name: &str) -> Option<Vec<u8>> {
    let path = format!("/sys/firmware/efi/efivars/{name}");
    std::fs::read(&path).ok()
}

fn is_secure_boot_enabled() -> bool {
    // EFI variable: SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c
    // First 4 bytes are attributes, 5th byte is the value (1 = enabled).
    read_efi_var("SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c")
        .map(|data| data.len() >= 5 && data[4] == 1)
        .unwrap_or(false)
}

fn is_setup_mode() -> bool {
    read_efi_var("SetupMode-8be4df61-93ca-11d2-aa0d-00e098032b8c")
        .map(|data| data.len() >= 5 && data[4] == 1)
        .unwrap_or(false)
}

fn detect_tpm() -> (bool, Option<String>) {
    // Check for TPM 2.0 device.
    if std::path::Path::new("/dev/tpmrm0").exists() || std::path::Path::new("/dev/tpm0").exists() {
        let version = std::fs::read_to_string("/sys/class/tpm/tpm0/tpm_version_major")
            .ok()
            .map(|v| format!("{}.0", v.trim()));
        return (true, version);
    }
    (false, None)
}

#[async_trait]
impl Controller for SecureBootController {
    fn name(&self) -> &'static str {
        "security.secureboot"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_SECURE_BOOT]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let secure_boot_enabled = is_secure_boot_enabled();
        let setup_mode = is_setup_mode();
        let (tpm_present, tpm_version) = detect_tpm();

        info!(
            controller = "security.secureboot",
            secure_boot = secure_boot_enabled,
            tpm = tpm_present,
            "secure boot status"
        );

        let spec = SecureBootSpec {
            secure_boot_enabled,
            setup_mode,
            tpm_present,
            tpm_version,
        };

        let phase = if secure_boot_enabled {
            "enabled"
        } else {
            "disabled"
        };

        let _ = self
            .store
            .put_typed(ResourceKey::global(RES_SECURE_BOOT, "system"), phase, &spec)
            .await;

        // Hardware state doesn't change at runtime — run once.
        Ok(ReconcileResult::Terminal)
    }
}
