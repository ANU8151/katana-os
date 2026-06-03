use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tracing::info;

use crate::models::BuildError;

#[derive(Clone)]
pub struct OciStore {
    repository: String,
}

impl OciStore {
    pub fn from_env(name: &str) -> Option<Self> {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().trim_end_matches('/').to_string())
            .filter(|value| !value.is_empty())
            .map(|repository| Self { repository })
    }

    pub async fn ensure_ready(&self) -> Result<(), BuildError> {
        let output = tokio::process::Command::new("oras")
            .arg("version")
            .output()
            .await
            .map_err(|error| BuildError::new(format!("execute oras: {error}")))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(BuildError::new("oras version failed"))
        }
    }

    pub async fn push(&self, tag: &str, files: &[PathBuf]) -> Result<(), BuildError> {
        let reference = self.reference(tag);
        let mut command = tokio::process::Command::new("oras");
        command.arg("push");
        apply_plain_http(&mut command);
        command.arg(&reference);
        for file in files {
            command.arg(file);
        }
        run(command, "push OCI artifact").await?;
        if let Ok(key) = std::env::var("KATANA_FACTORY_COSIGN_SIGNING_KEY") {
            let output = tokio::process::Command::new("cosign")
                .args(["sign", "--yes", "--key", &key, &reference])
                .output()
                .await
                .map_err(|error| BuildError::new(format!("execute cosign sign: {error}")))?;
            if !output.status.success() {
                return Err(BuildError::new(format!(
                    "cosign OCI signing failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
        }
        info!(%reference, "published OCI-backed factory object");
        Ok(())
    }

    pub async fn pull(&self, tag: &str, output_dir: &Path) -> Result<bool, BuildError> {
        tokio::fs::create_dir_all(output_dir)
            .await
            .map_err(|error| BuildError::new(format!("create OCI pull directory: {error}")))?;
        let reference = self.reference(tag);
        let mut command = tokio::process::Command::new("oras");
        command.arg("pull");
        apply_plain_http(&mut command);
        command.arg(&reference).arg("-o").arg(output_dir);
        let output = command
            .output()
            .await
            .map_err(|error| BuildError::new(format!("execute oras pull: {error}")))?;
        if !output.status.success() {
            return Ok(false);
        }
        info!(%reference, "restored OCI-backed factory object");
        Ok(true)
    }

    pub fn tag_for_filename(path: &Path) -> Result<String, BuildError> {
        let filename = path
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| BuildError::new("artifact path has no UTF-8 filename"))?;
        Ok(format!("sha256-{:x}", Sha256::digest(filename.as_bytes())))
    }

    fn reference(&self, tag: &str) -> String {
        format!("{}:{tag}", self.repository)
    }
}

fn apply_plain_http(command: &mut tokio::process::Command) {
    if std::env::var("KATANA_FACTORY_OCI_PLAIN_HTTP").as_deref() == Ok("1") {
        command.arg("--plain-http");
    }
}

async fn run(mut command: tokio::process::Command, operation: &str) -> Result<(), BuildError> {
    let output = command
        .output()
        .await
        .map_err(|error| BuildError::new(format!("execute oras to {operation}: {error}")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(BuildError::new(format!(
            "oras failed to {operation}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}
