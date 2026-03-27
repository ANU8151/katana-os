//! ExtensionStatusController — tracks extension service health.
//!
//! Scans the extension service spec directory for YAML definitions
//! and publishes health status for each discovered extension.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::debug;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{ExtensionStatusSpec, RES_EXTENSION_STATUS};

const EXTENSIONS_DIR: &str = "/etc/katana/extensions.d";

pub struct ExtensionStatusController {
    store: Arc<ResourceStore>,
}

impl ExtensionStatusController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn scan_extensions() -> Vec<ExtensionStatusSpec> {
    let Ok(entries) = std::fs::read_dir(EXTENSIONS_DIR) else {
        return vec![];
    };

    entries
        .flatten()
        .filter(|e| {
            e.path()
                .extension()
                .is_some_and(|ext| ext == "yaml" || ext == "yml")
        })
        .filter_map(|e| {
            let name = e.path().file_stem()?.to_string_lossy().to_string();

            // Check if the extension process is running via pidfile or pgrep.
            let pid_file = format!("/run/katana/extensions/{name}.pid");
            let running = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|pid| pid.trim().parse::<u32>().ok())
                .map(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists())
                .unwrap_or(false);

            Some(ExtensionStatusSpec {
                name,
                running,
                healthy: running,
                version: String::new(),
            })
        })
        .collect()
}

#[async_trait]
impl Controller for ExtensionStatusController {
    fn name(&self) -> &'static str {
        "runtime.extension_status"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_EXTENSION_STATUS]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let extensions = scan_extensions();

        for ext in &extensions {
            let _ = self
                .store
                .put_typed(
                    ResourceKey::global(RES_EXTENSION_STATUS, &ext.name),
                    if ext.healthy { "healthy" } else { "unhealthy" },
                    ext,
                )
                .await;
        }

        debug!(
            controller = "runtime.extension_status",
            count = extensions.len(),
            "extensions scanned"
        );

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
    }
}
