use std::{
    io::Cursor,
    path::{Path, PathBuf},
};

use flate2::read::GzDecoder;
use oci_distribution::{
    client::{Client, ImageLayer},
    secrets::RegistryAuth,
    Reference,
};
use tracing::info;

use crate::models::BuildError;

/// Layer media type for a raw vmlinuz kernel binary.
pub const MEDIA_TYPE_KERNEL: &str = "application/vnd.katana.kernel.v1+bin";

/// Layer media type for a raw initrd binary.
pub const MEDIA_TYPE_INITRD: &str = "application/vnd.katana.initrd.v1+bin";

/// Layer media type for a raw squashfs root filesystem image.
pub const MEDIA_TYPE_ROOTFS: &str = "application/vnd.katana.rootfs.v1+squashfs";

pub(crate) struct PulledLayer {
    pub layer: ImageLayer,
    pub digest: String,
    pub declared_size: i64,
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
) -> Result<Vec<PulledLayer>, BuildError> {
    let reference: Reference = oci_src
        .parse()
        .map_err(|e| BuildError::new(format!("parse OCI image reference '{oci_src}': {e}")))?;

    let client = Client::default();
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
            declared_mb = layer_mb(descriptor.size as usize),
            "starting OCI layer download"
        );

        let mut data = Vec::new();
        client
            .pull_blob(&reference, descriptor, &mut data)
            .await
            .map_err(|e| {
                BuildError::new(format!(
                    "pull OCI layer {} from '{oci_src}': {e}",
                    descriptor.digest
                ))
            })?;

        info!(
            image = %oci_src,
            layer_index = idx,
            media_type = %descriptor.media_type,
            digest = %descriptor.digest,
            downloaded_mb = layer_mb(data.len()),
            bytes = data.len(),
            "finished OCI layer download"
        );

        layers.push(PulledLayer {
            layer: ImageLayer::new(
                data,
                descriptor.media_type.clone(),
                descriptor.annotations.clone(),
            ),
            digest: descriptor.digest.clone(),
            declared_size: descriptor.size,
        });
    }

    Ok(layers)
}

/// Pull Katana boot assets from an OCI image reference.
///
/// Layers carrying Katana-specific media types are saved directly under
/// `asset_dir` as `vmlinuz`, `initrd`, and `rootfs.squashfs`.  Any
/// standard OCI tar/tar+gzip layers present in the image are extracted
/// into `asset_dir` as well (enabling mixed images that bundle additional
/// files alongside the named asset layers).
pub async fn pull_katana_oci_assets(oci_src: &str, asset_dir: &Path) -> Result<(), BuildError> {
    info!(image = %oci_src, "pulling Katana boot assets from OCI registry");

    let layers = pull_oci_layers(
        oci_src,
        &[
            MEDIA_TYPE_KERNEL,
            MEDIA_TYPE_INITRD,
            MEDIA_TYPE_ROOTFS,
            "application/vnd.oci.image.layer.v1.tar",
            "application/vnd.oci.image.layer.v1.tar+gzip",
            "application/vnd.docker.image.rootfs.diff.tar.gzip",
        ],
    )
    .await?;

    for pulled in &layers {
        let layer = &pulled.layer;
        match layer.media_type.as_str() {
            MEDIA_TYPE_KERNEL => {
                let dest = asset_dir.join("vmlinuz");
                tokio::fs::write(&dest, &layer.data)
                    .await
                    .map_err(|e| BuildError::new(format!("write vmlinuz: {e}")))?;
                info!(
                    media_type = %layer.media_type,
                    digest = %pulled.digest,
                    size_mb = layer_mb(layer.data.len()),
                    file = %dest.display(),
                    "successfully pulled layer into asset file"
                );
            }
            MEDIA_TYPE_INITRD => {
                let dest = asset_dir.join("initrd");
                tokio::fs::write(&dest, &layer.data)
                    .await
                    .map_err(|e| BuildError::new(format!("write initrd: {e}")))?;
                info!(
                    media_type = %layer.media_type,
                    digest = %pulled.digest,
                    size_mb = layer_mb(layer.data.len()),
                    file = %dest.display(),
                    "successfully pulled layer into asset file"
                );
            }
            MEDIA_TYPE_ROOTFS => {
                let dest = asset_dir.join("rootfs.squashfs");
                tokio::fs::write(&dest, &layer.data)
                    .await
                    .map_err(|e| BuildError::new(format!("write rootfs.squashfs: {e}")))?;
                info!(
                    media_type = %layer.media_type,
                    digest = %pulled.digest,
                    size_mb = layer_mb(layer.data.len()),
                    file = %dest.display(),
                    "successfully pulled layer into asset file"
                );
            }
            other if other.starts_with("application/vnd.katana.") => {
                let dest = asset_dir.join("katana-artifact.bin");
                tokio::fs::write(&dest, &layer.data).await.map_err(|e| {
                    BuildError::new(format!("write generic Katana artifact layer: {e}"))
                })?;
                info!(
                    media_type = %other,
                    digest = %pulled.digest,
                    size_mb = layer_mb(layer.data.len()),
                    file = %dest.display(),
                    "successfully pulled layer into asset file"
                );
            }
            other => {
                extract_tar_layer(other, &layer.data, asset_dir).await?;
                info!(
                    media_type = %other,
                    digest = %pulled.digest,
                    size_mb = layer_mb(layer.data.len()),
                    file = %asset_dir.display(),
                    "successfully pulled and extracted archive layer"
                );
            }
        }
    }

    Ok(())
}

pub(crate) fn layer_mb(bytes: usize) -> f64 {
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
    data: &[u8],
    target_dir: &Path,
) -> Result<(), BuildError> {
    let media_type = media_type.to_string();
    let data = data.to_vec();
    let target_dir: PathBuf = target_dir.to_path_buf();

    tokio::task::spawn_blocking(move || {
        if media_type.ends_with("+gzip") || media_type.ends_with(".gzip") {
            let decoder = GzDecoder::new(Cursor::new(data));
            let mut archive = tar::Archive::new(decoder);
            archive.unpack(&target_dir).map_err(|e| {
                BuildError::new(format!(
                    "extract gzip OCI layer into {}: {e}",
                    target_dir.display()
                ))
            })
        } else if media_type.ends_with(".tar") || media_type.ends_with("v1.tar") {
            let mut archive = tar::Archive::new(Cursor::new(data));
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
