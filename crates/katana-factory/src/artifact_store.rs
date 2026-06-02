use std::path::{Path, PathBuf};

use tracing::info;
use uuid::Uuid;

use crate::models::BuildError;

#[derive(Clone)]
pub struct ArtifactStore {
    root: Option<PathBuf>,
}

impl ArtifactStore {
    pub fn from_env() -> Self {
        Self {
            root: std::env::var("KATANA_FACTORY_OBJECT_STORE_DIR")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
        }
    }

    pub fn configured(&self) -> bool {
        self.root.is_some()
    }

    pub fn resolve(&self, artifact: &Path) -> Option<PathBuf> {
        Some(self.root.as_ref()?.join(artifact.file_name()?))
    }

    pub async fn ensure_ready(&self) -> Result<(), BuildError> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        tokio::fs::create_dir_all(root)
            .await
            .map_err(|e| BuildError::new(format!("create shared artifact store: {e}")))?;
        let probe = root.join(".readyz");
        tokio::fs::write(&probe, b"ready")
            .await
            .map_err(|e| BuildError::new(format!("write shared artifact store probe: {e}")))?;
        tokio::fs::remove_file(&probe)
            .await
            .map_err(|e| BuildError::new(format!("remove shared artifact store probe: {e}")))
    }

    pub async fn restore(&self, artifact: &Path) -> Result<bool, BuildError> {
        let Some(source) = self.resolve(artifact) else {
            return Ok(false);
        };
        if !source.exists() {
            return Ok(false);
        }
        copy_bundle(&source, artifact).await?;
        info!(
            source = %source.display(),
            artifact = %artifact.display(),
            "restored verified artifact bundle from shared store"
        );
        Ok(true)
    }

    pub async fn publish(&self, artifact: &Path) -> Result<(), BuildError> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        self.ensure_ready().await?;
        let Some(filename) = artifact.file_name() else {
            return Err(BuildError::new("artifact path has no filename"));
        };
        let destination = root.join(filename);
        copy_bundle(artifact, &destination).await?;
        info!(
            artifact = %artifact.display(),
            destination = %destination.display(),
            "published verified artifact bundle to shared store"
        );
        Ok(())
    }
}

async fn copy_bundle(source: &Path, destination: &Path) -> Result<(), BuildError> {
    copy_atomic(source, destination).await?;
    for suffix in [".attestation.json", ".attestation.ed25519"] {
        copy_atomic(
            Path::new(&format!("{}{}", source.display(), suffix)),
            Path::new(&format!("{}{}", destination.display(), suffix)),
        )
        .await?;
    }
    Ok(())
}

async fn copy_atomic(source: &Path, destination: &Path) -> Result<(), BuildError> {
    if let Some(parent) = destination.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| BuildError::new(format!("create {}: {e}", parent.display())))?;
    }
    let temporary = destination.with_extension(format!(
        "{}.tmp-{}",
        destination
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default(),
        Uuid::new_v4()
    ));
    tokio::fs::copy(source, &temporary)
        .await
        .map_err(|e| BuildError::new(format!("copy {}: {e}", source.display())))?;
    tokio::fs::rename(&temporary, destination)
        .await
        .map_err(|e| BuildError::new(format!("publish {}: {e}", destination.display())))
}
