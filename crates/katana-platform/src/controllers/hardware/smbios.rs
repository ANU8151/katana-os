//! SmbiosController — reads DMI/SMBIOS data from `/sys/class/dmi/id/`.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::debug;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{SmbiosSpec, RES_SMBIOS};

pub struct SmbiosController {
    store: Arc<ResourceStore>,
}

impl SmbiosController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn read_dmi(field: &str) -> String {
    std::fs::read_to_string(format!("/sys/class/dmi/id/{field}"))
        .unwrap_or_default()
        .trim()
        .to_string()
}

#[async_trait]
impl Controller for SmbiosController {
    fn name(&self) -> &'static str {
        "hardware.smbios"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_SMBIOS]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let spec = SmbiosSpec {
            manufacturer: read_dmi("sys_vendor"),
            product_name: read_dmi("product_name"),
            serial_number: read_dmi("product_serial"),
            uuid: read_dmi("product_uuid"),
            bios_vendor: read_dmi("bios_vendor"),
            bios_version: read_dmi("bios_version"),
            board_name: read_dmi("board_name"),
        };

        debug!(
            controller = "hardware.smbios",
            manufacturer = %spec.manufacturer,
            product = %spec.product_name,
            "SMBIOS data collected"
        );

        let _ = self
            .store
            .put_typed(ResourceKey::global(RES_SMBIOS, "system"), "ready", &spec)
            .await;

        // SMBIOS data is static — only reconcile once.
        Ok(ReconcileResult::Terminal)
    }
}
