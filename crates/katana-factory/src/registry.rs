use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use oci_distribution::{
    client::{Client, ClientConfig},
    secrets::RegistryAuth,
    Reference,
};
use tokio::io::AsyncWriteExt;
use tracing::info;

use crate::models::BuildError;
pub use katana_common::installer_artifact::{
    MEDIA_TYPE_INITRD, MEDIA_TYPE_INSTALLER_MANIFEST, MEDIA_TYPE_INSTALLER_SIGNATURE,
    MEDIA_TYPE_KERNEL, MEDIA_TYPE_ROOTFS, MEDIA_TYPE_SYSTEMD_BOOT_EFI, MEDIA_TYPE_UKI_STUB,
    MEDIA_TYPE_VERITY, MEDIA_TYPE_VERITY_PARAMS,
};

pub(crate) struct PulledLayer {
    pub media_type: String,
    pub digest: String,
    pub declared_size: i64,
    pub path: PathBuf,
    pub downloaded_size: u64,
}

pub(crate) fn registry_auth() -> RegistryAuth {
    let token = env_var("KATANA_FACTORY_REGISTRY_TOKEN").or_else(|| env_var("GITHUB_TOKEN"));
    let Some(token) = token else {
        return RegistryAuth::Anonymous;
    };

    let username =
        env_var("KATANA_FACTORY_REGISTRY_USER").unwrap_or_else(|| "x-access-token".to_string());
    info!(
        username = %username,
        "using authenticated OCI registry access from environment"
    );
    RegistryAuth::Basic(username, token)
}

pub(crate) async fn pull_oci_layers(
    oci_src: &str,
    accepted_media_types: &[&str],
    layer_dir: &Path,
) -> Result<Vec<PulledLayer>, BuildError> {
    tokio::fs::create_dir_all(layer_dir).await.map_err(|e| {
        BuildError::new(format!(
            "create OCI layer directory {}: {e}",
            layer_dir.display()
        ))
    })?;

    let reference: Reference = oci_src
        .parse()
        .map_err(|e| BuildError::new(format!("parse OCI image reference '{oci_src}': {e}")))?;

    // oci-distribution does not expose reqwest timeout knobs directly. Its
    // default reqwest client has no global request timeout, so the important
    // constraint here is to stream large blobs to disk instead of buffering.
    let client = Client::new(ClientConfig {
        max_concurrent_download: 1,
        ..ClientConfig::default()
    });
    let auth = registry_auth();
    let (manifest, manifest_digest) = client
        .pull_image_manifest(&reference, &auth)
        .await
        .map_err(|e| BuildError::new(format!("pull OCI manifest '{oci_src}': {e}")))?;

    if manifest.layers.is_empty() {
        return Err(BuildError::new(format!(
            "OCI image '{oci_src}' contained no layers"
        )));
    }

    info!(
        image = %oci_src,
        manifest_digest = %manifest_digest,
        layers = manifest.layers.len(),
        "pulled OCI manifest"
    );

    let mut layers = Vec::with_capacity(manifest.layers.len());
    for (idx, descriptor) in manifest.layers.iter().enumerate() {
        if !accepted_media_types
            .iter()
            .any(|media_type| *media_type == descriptor.media_type)
            && !descriptor.media_type.starts_with("application/vnd.katana.")
        {
            return Err(BuildError::new(format!(
                "unsupported OCI layer media type: {}",
                descriptor.media_type
            )));
        }

        info!(
            image = %oci_src,
            layer_index = idx,
            media_type = %descriptor.media_type,
            digest = %descriptor.digest,
            declared_mb = layer_mb(descriptor.size.max(0) as u64),
            "starting OCI layer download"
        );

        let layer_path = layer_dir.join(format!("layer-{idx}.blob"));
        let file = tokio::fs::File::create(&layer_path).await.map_err(|e| {
            BuildError::new(format!("create OCI layer {}: {e}", layer_path.display()))
        })?;
        let mut writer = tokio::io::BufWriter::new(file);
        client
            .pull_blob(&reference, descriptor, &mut writer)
            .await
            .map_err(|e| {
                BuildError::new(format!(
                    "pull OCI layer {} from '{oci_src}': {e}",
                    descriptor.digest
                ))
            })?;
        writer.flush().await.map_err(|e| {
            BuildError::new(format!("flush OCI layer {}: {e}", layer_path.display()))
        })?;
        let downloaded_size = tokio::fs::metadata(&layer_path)
            .await
            .map_err(|e| BuildError::new(format!("stat OCI layer {}: {e}", layer_path.display())))?
            .len();

        info!(
            image = %oci_src,
            layer_index = idx,
            media_type = %descriptor.media_type,
            digest = %descriptor.digest,
            downloaded_mb = layer_mb(downloaded_size),
            bytes = downloaded_size,
            file = %layer_path.display(),
            "finished OCI layer download"
        );

        layers.push(PulledLayer {
            media_type: descriptor.media_type.clone(),
            digest: descriptor.digest.clone(),
            declared_size: descriptor.size,
            path: layer_path,
            downloaded_size,
        });
    }

    Ok(layers)
}

pub(crate) async fn verify_cosign_reference(oci_src: &str) -> Result<(), BuildError> {
    let Ok(public_key) = std::env::var("KATANA_FACTORY_COSIGN_PUBLIC_KEY") else {
        return Ok(());
    };
    if public_key.trim().is_empty() {
        return Err(BuildError::new(
            "KATANA_FACTORY_COSIGN_PUBLIC_KEY must not be empty when configured",
        ));
    }
    let dir = tempfile::tempdir()
        .map_err(|e| BuildError::new(format!("create cosign key directory: {e}")))?;
    let key_path = dir.path().join("cosign.pub");
    tokio::fs::write(&key_path, public_key)
        .await
        .map_err(|e| BuildError::new(format!("write cosign public key: {e}")))?;
    let output = tokio::process::Command::new("cosign")
        .args(["verify", "--key"])
        .arg(&key_path)
        .arg(oci_src)
        .output()
        .await
        .map_err(|e| BuildError::new(format!("execute cosign verify for {oci_src}: {e}")))?;
    if !output.status.success() {
        return Err(BuildError::new(format!(
            "cosign verification failed for {oci_src}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    info!(image = %oci_src, "cosign OCI signature verified for factory input");
    Ok(())
}

/// Pull Katana boot assets from an OCI image reference.
///
/// Layers carrying Katana-specific media types are saved directly under
/// `asset_dir` as `vmlinuz`, `initrd`, `rootfs.squashfs`, and
/// `systemd-bootx64.efi`. Any standard OCI tar/tar+gzip layers present
/// in the image are extracted into `asset_dir` as well (enabling mixed
/// images that bundle additional files alongside the named asset layers).
pub async fn pull_katana_oci_assets(oci_src: &str, asset_dir: &Path) -> Result<(), BuildError> {
    info!(image = %oci_src, "pulling Katana boot assets from OCI registry");

    let layers = pull_oci_layers(
        oci_src,
        &[
            MEDIA_TYPE_KERNEL,
            MEDIA_TYPE_INITRD,
            MEDIA_TYPE_ROOTFS,
            MEDIA_TYPE_SYSTEMD_BOOT_EFI,
            MEDIA_TYPE_UKI_STUB,
            MEDIA_TYPE_VERITY,
            MEDIA_TYPE_VERITY_PARAMS,
            MEDIA_TYPE_INSTALLER_MANIFEST,
            MEDIA_TYPE_INSTALLER_SIGNATURE,
            "application/vnd.oci.image.layer.v1.tar",
            "application/vnd.oci.image.layer.v1.tar+gzip",
            "application/vnd.docker.image.rootfs.diff.tar.gzip",
        ],
        &asset_dir.join(".oci-layers"),
    )
    .await?;

    for pulled in &layers {
        match pulled.media_type.as_str() {
            MEDIA_TYPE_KERNEL => {
                let dest = asset_dir.join("vmlinuz");
                tokio::fs::copy(&pulled.path, &dest)
                    .await
                    .map_err(|e| BuildError::new(format!("write vmlinuz: {e}")))?;
                info!(
                    media_type = %pulled.media_type,
                    digest = %pulled.digest,
                    size_mb = layer_mb(pulled.downloaded_size),
                    file = %dest.display(),
                    "successfully pulled layer into asset file"
                );
            }
            MEDIA_TYPE_INITRD => {
                let dest = asset_dir.join("initrd");
                tokio::fs::copy(&pulled.path, &dest)
                    .await
                    .map_err(|e| BuildError::new(format!("write initrd: {e}")))?;
                info!(
                    media_type = %pulled.media_type,
                    digest = %pulled.digest,
                    size_mb = layer_mb(pulled.downloaded_size),
                    file = %dest.display(),
                    "successfully pulled layer into asset file"
                );
            }
            MEDIA_TYPE_ROOTFS => {
                let dest = asset_dir.join("rootfs.squashfs");
                tokio::fs::copy(&pulled.path, &dest)
                    .await
                    .map_err(|e| BuildError::new(format!("write rootfs.squashfs: {e}")))?;
                info!(
                    media_type = %pulled.media_type,
                    digest = %pulled.digest,
                    size_mb = layer_mb(pulled.downloaded_size),
                    file = %dest.display(),
                    "successfully pulled layer into asset file"
                );
            }
            MEDIA_TYPE_SYSTEMD_BOOT_EFI => {
                let dest = asset_dir.join("systemd-bootx64.efi");
                tokio::fs::copy(&pulled.path, &dest)
                    .await
                    .map_err(|e| BuildError::new(format!("write systemd-bootx64.efi: {e}")))?;
                info!(
                    media_type = %pulled.media_type,
                    digest = %pulled.digest,
                    size_mb = layer_mb(pulled.downloaded_size),
                    file = %dest.display(),
                    "successfully pulled layer into asset file"
                );
            }
            MEDIA_TYPE_UKI_STUB => {
                let dest = asset_dir.join("linuxx64.efi.stub");
                tokio::fs::copy(&pulled.path, &dest)
                    .await
                    .map_err(|e| BuildError::new(format!("write linuxx64.efi.stub: {e}")))?;
                info!(
                    media_type = %pulled.media_type,
                    digest = %pulled.digest,
                    size_mb = layer_mb(pulled.downloaded_size),
                    file = %dest.display(),
                    "successfully pulled layer into asset file"
                );
            }
            MEDIA_TYPE_VERITY => {
                let dest = asset_dir.join("rootfs.squashfs.verity");
                tokio::fs::copy(&pulled.path, &dest)
                    .await
                    .map_err(|e| BuildError::new(format!("write rootfs.squashfs.verity: {e}")))?;
            }
            MEDIA_TYPE_VERITY_PARAMS => {
                let dest = asset_dir.join("verity.params");
                tokio::fs::copy(&pulled.path, &dest)
                    .await
                    .map_err(|e| BuildError::new(format!("write verity.params: {e}")))?;
            }
            MEDIA_TYPE_INSTALLER_MANIFEST => {
                let dest = asset_dir.join(katana_common::installer_artifact::MANIFEST_FILE);
                tokio::fs::copy(&pulled.path, &dest)
                    .await
                    .map_err(|e| BuildError::new(format!("write installer manifest: {e}")))?;
            }
            MEDIA_TYPE_INSTALLER_SIGNATURE => {
                let dest = asset_dir.join(katana_common::installer_artifact::SIGNATURE_FILE);
                tokio::fs::copy(&pulled.path, &dest)
                    .await
                    .map_err(|e| BuildError::new(format!("write installer signature: {e}")))?;
            }
            other if other.starts_with("application/vnd.katana.") => {
                let dest = asset_dir.join("katana-artifact.bin");
                tokio::fs::copy(&pulled.path, &dest).await.map_err(|e| {
                    BuildError::new(format!("write generic Katana artifact layer: {e}"))
                })?;
                info!(
                    media_type = %other,
                    digest = %pulled.digest,
                    size_mb = layer_mb(pulled.downloaded_size),
                    file = %dest.display(),
                    "successfully pulled layer into asset file"
                );
            }
            other => {
                extract_tar_layer(other, &pulled.path, asset_dir).await?;
                info!(
                    media_type = %other,
                    digest = %pulled.digest,
                    size_mb = layer_mb(pulled.downloaded_size),
                    file = %asset_dir.display(),
                    "successfully pulled and extracted archive layer"
                );
            }
        }
    }

    Ok(())
}

pub(crate) fn layer_mb(bytes: impl Into<u64>) -> f64 {
    let bytes = bytes.into();
    bytes as f64 / 1024.0 / 1024.0
}

fn env_var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

async fn extract_tar_layer(
    media_type: &str,
    layer_path: &Path,
    target_dir: &Path,
) -> Result<(), BuildError> {
    let media_type = media_type.to_string();
    let layer_path = layer_path.to_path_buf();
    let target_dir: PathBuf = target_dir.to_path_buf();

    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&layer_path).map_err(|e| {
            BuildError::new(format!("open OCI layer {}: {e}", layer_path.display()))
        })?;
        if media_type.ends_with("+gzip") || media_type.ends_with(".gzip") {
            let decoder = GzDecoder::new(file);
            let mut archive = tar::Archive::new(decoder);
            archive.unpack(&target_dir).map_err(|e| {
                BuildError::new(format!(
                    "extract gzip OCI layer into {}: {e}",
                    target_dir.display()
                ))
            })
        } else if media_type.ends_with(".tar") || media_type.ends_with("v1.tar") {
            let mut archive = tar::Archive::new(file);
            archive.unpack(&target_dir).map_err(|e| {
                BuildError::new(format!(
                    "extract tar OCI layer into {}: {e}",
                    target_dir.display()
                ))
            })
        } else {
            Err(BuildError::new(format!(
                "unsupported OCI layer media type: {media_type}"
            )))
        }
    })
    .await
    .map_err(|e| BuildError::new(format!("join OCI tar layer extraction: {e}")))?
}
