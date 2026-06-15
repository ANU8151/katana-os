use std::path::{Path, PathBuf};

use oci_distribution::{client::Client, Reference};
use serde::de::DeserializeOwned;

use crate::{
    models::{BuildError, OfficialExtension, OfficialOverlay},
    registry,
};

const DEFAULT_BASE_IMAGE: &str = "ghcr.io/anu8151/katana:v0.1.0";

pub async fn versions() -> Result<Vec<String>, BuildError> {
    if let Some(versions) = env_csv("KATANA_FACTORY_VERSIONS") {
        return Ok(sort_versions(versions));
    }

    let image = std::env::var("KATANA_FACTORY_BASE_IMAGE")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_IMAGE.to_string());
    let reference: Reference = image
        .parse()
        .map_err(|e| BuildError::new(format!("parse base image reference '{image}': {e}")))?;
    let response = Client::default()
        .list_tags(&reference, &registry::registry_auth(), None, None)
        .await
        .map_err(|e| BuildError::new(format!("discover versions from registry tags: {e}")))?;
    Ok(sort_versions(
        response
            .tags
            .into_iter()
            .filter(|tag| tag.starts_with('v'))
            .collect(),
    ))
}

pub async fn extensions(version: &str) -> Result<Vec<OfficialExtension>, BuildError> {
    read_versioned_catalog(version, "extensions.json").await
}

pub async fn overlays(version: &str) -> Result<Vec<OfficialOverlay>, BuildError> {
    read_versioned_catalog(version, "overlays.json").await
}

pub fn catalog_dir() -> PathBuf {
    std::env::var("KATANA_FACTORY_CATALOG_DIR")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join("build/_factory/catalog"))
}

fn workspace_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest)
}

async fn read_versioned_catalog<T: DeserializeOwned>(
    version: &str,
    filename: &str,
) -> Result<Vec<T>, BuildError> {
    validate_version(version)?;
    let path = catalog_dir().join(version).join(filename);
    match tokio::fs::read(&path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| BuildError::new(format!("parse catalog {}: {e}", path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(BuildError::new(format!(
            "read catalog {}: {error}",
            path.display()
        ))),
    }
}

pub fn validate_version(version: &str) -> Result<(), BuildError> {
    if !version.is_empty()
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Ok(());
    }
    Err(BuildError::new(format!("invalid version '{version}'")))
}

fn env_csv(name: &str) -> Option<Vec<String>> {
    let values = std::env::var(name).ok()?;
    Some(
        values
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

fn sort_versions(mut versions: Vec<String>) -> Vec<String> {
    versions.sort_unstable();
    versions.dedup();
    versions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_validation_rejects_paths() {
        assert!(validate_version("v1.2.3-alpha.1").is_ok());
        assert!(validate_version("../secret").is_err());
    }

    #[test]
    fn sorting_versions_removes_duplicates() {
        assert_eq!(
            sort_versions(vec!["v1.2.0".into(), "v1.1.0".into(), "v1.2.0".into()]),
            vec!["v1.1.0", "v1.2.0"]
        );
    }
}
