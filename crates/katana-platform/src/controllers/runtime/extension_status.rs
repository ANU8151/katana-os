//! ExtensionStatusController — tracks extension service health.
//!
//! Scans the extension service spec directory for YAML definitions
//! and publishes health status for each discovered extension.

use async_trait::async_trait;
use katana_common::installer_artifact::ExtensionArtifact;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use tracing::debug;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{ExtensionStatusSpec, RES_EXTENSION_STATUS};

const EXTENSIONS_DIR: &str = "/etc/katana/extensions.d";
const INSTALLED_EXTENSIONS_PATH: &str = "/usr/lib/katana/extensions/installed.json";

pub struct ExtensionStatusController {
    store: Arc<ResourceStore>,
}

impl ExtensionStatusController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn scan_extensions() -> Vec<ExtensionStatusSpec> {
    let installed = load_installed_extensions(INSTALLED_EXTENSIONS_PATH);
    let yaml_names = scan_extension_spec_names(EXTENSIONS_DIR);
    let mut names = installed.keys().cloned().collect::<BTreeSet<_>>();
    names.extend(yaml_names);

    names
        .into_iter()
        .map(|name| {
            let artifact = installed.get(&name);
            extension_status_from_artifact(&name, artifact)
        })
        .collect()
}

fn scan_extension_spec_names(path: &str) -> BTreeSet<String> {
    let Ok(entries) = std::fs::read_dir(path) else {
        return BTreeSet::new();
    };

    entries
        .flatten()
        .filter(|e| {
            e.path()
                .extension()
                .is_some_and(|ext| ext == "yaml" || ext == "yml")
        })
        .filter_map(|e| e.path().file_stem()?.to_string_lossy().parse().ok())
        .collect()
}

fn load_installed_extensions(path: &str) -> HashMap<String, ExtensionArtifact> {
    let Ok(bytes) = std::fs::read(path) else {
        return HashMap::new();
    };
    let Ok(extensions): Result<Vec<ExtensionArtifact>, _> = serde_json::from_slice(&bytes) else {
        return HashMap::new();
    };
    extensions
        .into_iter()
        .map(|extension| (extension.name.clone(), extension))
        .collect()
}

fn extension_status_from_artifact(
    name: &str,
    artifact: Option<&ExtensionArtifact>,
) -> ExtensionStatusSpec {
    let running = extension_process_running(name);
    ExtensionStatusSpec {
        name: name.to_string(),
        running,
        healthy: running,
        version: artifact
            .map(|artifact| artifact.compatible_version.clone())
            .unwrap_or_default(),
        image: artifact
            .map(|artifact| artifact.image.clone())
            .unwrap_or_default(),
        digest: artifact
            .map(|artifact| artifact.digest.clone())
            .unwrap_or_default(),
        compatible_version: artifact
            .map(|artifact| artifact.compatible_version.clone())
            .unwrap_or_default(),
        source: if artifact.is_some() {
            "installed-manifest"
        } else {
            "extension-spec"
        }
        .to_string(),
    }
}

fn extension_process_running(name: &str) -> bool {
    let pid_file = format!("/run/katana/extensions/{name}.pid");
    std::fs::read_to_string(&pid_file)
        .ok()
        .and_then(|pid| pid.trim().parse::<u32>().ok())
        .map(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists())
        .unwrap_or(false)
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
