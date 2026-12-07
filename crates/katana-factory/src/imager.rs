use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::info;
use uuid::Uuid;

use crate::{
    builder,
    models::{BuildError, BuildImageResponse, Schematic},
};

#[derive(Debug, Deserialize, Serialize)]
pub struct ImagerRequest {
    pub schematic_id: String,
    pub format: String,
    pub schematic: Schematic,
}

pub async fn build_image(
    id: &str,
    version: &str,
    format: &str,
    schematic: &Schematic,
) -> Result<BuildImageResponse, BuildError> {
    if local_mode() {
        info!(version, "using explicit in-process katana-imager fallback");
        return builder::build_image(id, format, schematic).await;
    }

    let workspace = workspace_root();
    let exchange = workspace.join("build/_factory/imager");
    tokio::fs::create_dir_all(&exchange)
        .await
        .map_err(|error| BuildError::new(format!("create imager exchange directory: {error}")))?;
    let request_id = Uuid::new_v4().to_string();
    let request = exchange.join(format!("{request_id}.request.json"));
    let response = exchange.join(format!("{request_id}.response.json"));
    tokio::fs::write(
        &request,
        serde_json::to_vec_pretty(&ImagerRequest {
            schematic_id: id.to_string(),
            format: format.to_string(),
            schematic: schematic.clone(),
        })
        .map_err(|error| BuildError::new(format!("serialize imager request: {error}")))?,
    )
    .await
    .map_err(|error| BuildError::new(format!("write imager request: {error}")))?;

    let runtime =
        std::env::var("KATANA_FACTORY_IMAGER_RUNTIME").unwrap_or_else(|_| "docker".into());
    if !runtime
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(BuildError::new("invalid KATANA_FACTORY_IMAGER_RUNTIME"));
    }
    let image = imager_image(version)?;
    crate::registry::verify_cosign_reference(&image).await?;
    let mut command = tokio::process::Command::new(&runtime);
    command
        .args(["run", "--rm"])
        .arg("-v")
        .arg(format!("{}:/workspace", workspace.display()))
        .args(["-e", "KATANA_FACTORY_WORKSPACE_ROOT=/workspace"]);
    if std::env::var("KATANA_FACTORY_IMAGER_PRIVILEGED").as_deref() == Ok("1") {
        command.arg("--privileged");
    }
    for name in [
        "KATANA_FACTORY_BASE_IMAGE",
        "KATANA_FACTORY_COSIGN_PUBLIC_KEY",
        "KATANA_FACTORY_LOCAL_MODE",
        "KATANA_FACTORY_SIGNING_KEY_HEX",
        "KATANA_FACTORY_TRUSTED_PUBLIC_KEY_HEX",
        "KATANA_FACTORY_VERIFY_PUBLIC_KEY_HEX",
        "KATANA_FACTORY_SECUREBOOT_SIGNING_KEY",
        "KATANA_FACTORY_SECUREBOOT_SIGNING_CERT",
        "KATANA_FACTORY_STATIC_LOADER",
        "KATANA_FACTORY_SYSTEMD_BOOT_EFI",
        "KATANA_FACTORY_UKI_STUB",
        "KATANA_FACTORY_REGISTRY_TOKEN",
        "KATANA_FACTORY_REGISTRY_USER",
        "GITHUB_TOKEN",
    ] {
        if std::env::var_os(name).is_some() {
            command.args(["-e", name]);
            mount_env_path(&mut command, name);
        }
    }
    command
        .arg(&image)
        .args(["imager-build"])
        .arg(container_path(&workspace, &request)?)
        .arg(container_path(&workspace, &response)?);

    info!(
        version,
        image,
        format,
        schematic_id = id,
        "starting versioned katana-imager container"
    );
    let output = command
        .output()
        .await
        .map_err(|error| BuildError::new(format!("execute {runtime} imager container: {error}")))?;
    if !output.status.success() {
        return Err(BuildError::new(format!(
            "katana-imager {image} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let bytes = tokio::fs::read(&response)
        .await
        .map_err(|error| BuildError::new(format!("read imager response: {error}")))?;
    let result = serde_json::from_slice(&bytes)
        .map_err(|error| BuildError::new(format!("parse imager response: {error}")))?;
    let _ = tokio::fs::remove_file(request).await;
    let _ = tokio::fs::remove_file(response).await;
    Ok(result)
}

fn mount_env_path(command: &mut tokio::process::Command, name: &str) {
    let Some(path) = std::env::var_os(name).map(PathBuf::from) else {
        return;
    };
    if path.is_absolute() && path.exists() {
        command
            .arg("-v")
            .arg(format!("{}:{}:ro", path.display(), path.display()));
    }
}

pub async fn run_request(request: &Path, response: &Path) -> Result<(), BuildError> {
    let bytes = tokio::fs::read(request)
        .await
        .map_err(|error| BuildError::new(format!("read imager request: {error}")))?;
    let request: ImagerRequest = serde_json::from_slice(&bytes)
        .map_err(|error| BuildError::new(format!("parse imager request: {error}")))?;
    let result =
        builder::build_image(&request.schematic_id, &request.format, &request.schematic).await?;
    tokio::fs::write(
        response,
        serde_json::to_vec_pretty(&result)
            .map_err(|error| BuildError::new(format!("serialize imager response: {error}")))?,
    )
    .await
    .map_err(|error| BuildError::new(format!("write imager response: {error}")))
}

fn imager_image(version: &str) -> Result<String, BuildError> {
    crate::catalog::validate_version(version)?;
    let template = std::env::var("KATANA_FACTORY_IMAGER_IMAGE_TEMPLATE")
        .unwrap_or_else(|_| "ghcr.io/anu8151/katana-imager:{version}".into());
    if !template.contains("{version}") {
        return Err(BuildError::new(
            "KATANA_FACTORY_IMAGER_IMAGE_TEMPLATE must contain {version}",
        ));
    }
    Ok(template.replace("{version}", version))
}

fn local_mode() -> bool {
    std::env::var("KATANA_FACTORY_IMAGER_LOCAL").as_deref() == Ok("1")
}

fn workspace_root() -> PathBuf {
    std::env::var("KATANA_FACTORY_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            manifest
                .parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .unwrap_or(manifest)
        })
}

fn container_path(workspace: &Path, path: &Path) -> Result<String, BuildError> {
    let relative = path
        .strip_prefix(workspace)
        .map_err(|_| BuildError::new("imager exchange path is outside workspace"))?;
    Ok(Path::new("/workspace").join(relative).display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versioned_image_template_is_expanded() {
        std::env::remove_var("KATANA_FACTORY_IMAGER_IMAGE_TEMPLATE");
        assert_eq!(
            imager_image("v1.2.3").unwrap(),
            "ghcr.io/anu8151/katana-imager:v1.2.3"
        );
    }
}
