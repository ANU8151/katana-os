//! UniqueTokenController — generates a unique machine token per boot.
//!
//! The token changes on each boot (unlike NodeIdentity which persists).
//! Used for session identification and boot-level deduplication.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::info;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{UniqueTokenSpec, RES_UNIQUE_TOKEN};

pub struct UniqueTokenController {
    store: Arc<ResourceStore>,
}

impl UniqueTokenController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn generate_boot_token() -> String {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut buf);
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn read_boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap_or_default()
        .trim()
        .to_string()
}

#[async_trait]
impl Controller for UniqueTokenController {
    fn name(&self) -> &'static str {
        "runtime.unique_token"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_UNIQUE_TOKEN]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let boot_id = read_boot_id();
        let token = generate_boot_token();

        info!(
            controller = "runtime.unique_token",
            boot_id = %boot_id,
            "unique token generated"
        );

        let spec = UniqueTokenSpec { token, boot_id };

        let _ = self
            .store
            .put_typed(
                ResourceKey::global(RES_UNIQUE_TOKEN, "current"),
                "ready",
                &spec,
            )
            .await;

        // Runs once per boot.
        Ok(ReconcileResult::Terminal)
    }
}
