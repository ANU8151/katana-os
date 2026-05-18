use std::{
    io::Cursor,
    path::{Path, PathBuf},
};

use flate2::read::GzDecoder;
use oci_distribution::{client::Client, secrets::RegistryAuth, Reference};
use tracing::info;

use crate::models::BuildError;

/// Layer media type for a raw vmlinuz kernel binary.
pub const MEDIA_TYPE_KERNEL: &str = "application/vnd.katana.kernel.v1+bin";

/// Layer media type for a raw initrd binary.
pub const MEDIA_TYPE_INITRD: &str = "application/vnd.katana.initrd.v1+bin";

/// Layer media type for a raw squashfs root filesystem image.
pub const MEDIA_TYPE_ROOTFS: &str = "application/vnd.katana.rootfs.v1+squashfs";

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

/// Pull Katana boot assets from an OCI image reference.
///
/// Layers carrying Katana-specific media types are saved directly under
/// `asset_dir` as `vmlinuz`, `initrd`, and `rootfs.squashfs`.  Any
/// standard OCI tar/tar+gzip layers present in the image are extracted
/// into `asset_dir` as well (enabling mixed images that bundle additional
/// files alongside the named asset layers).
pub async fn pull_katana_oci_assets(oci_src: &str, asset_dir: &Path) -> Result<(), BuildError> {
    let reference: Reference = oci_src
        .parse()
        .map_err(|e| BuildError::new(format!("parse OCI image reference '{oci_src}': {e}")))?;

    info!(image = %oci_src, "pulling Katana boot assets from OCI registry");

    let client = Client::default();
    let auth = registry_auth();
    let image = client
        .pull(
            &reference,
            &auth,
            vec![
                MEDIA_TYPE_KERNEL,
                MEDIA_TYPE_INITRD,
                MEDIA_TYPE_ROOTFS,
                "application/vnd.oci.image.layer.v1.tar",
                "application/vnd.oci.image.layer.v1.tar+gzip",
                "application/vnd.docker.image.rootfs.diff.tar.gzip",
            ],
        )
        .await
        .map_err(|e| BuildError::new(format!("pull OCI image '{oci_src}': {e}")))?;

    if image.layers.is_empty() {
        return Err(BuildError::new(format!(
            "OCI image '{oci_src}' contained no layers"
        )));
    }

    for layer in &image.layers {
        match layer.media_type.as_str() {
            MEDIA_TYPE_KERNEL => {
                let dest = asset_dir.join("vmlinuz");
                tokio::fs::write(&dest, &layer.data)
                    .await
                    .map_err(|e| BuildError::new(format!("write vmlinuz: {e}")))?;
                info!(bytes = layer.data.len(), "saved kernel layer as vmlinuz");
            }
            MEDIA_TYPE_INITRD => {
                let dest = asset_dir.join("initrd");
                tokio::fs::write(&dest, &layer.data)
                    .await
                    .map_err(|e| BuildError::new(format!("write initrd: {e}")))?;
                info!(bytes = layer.data.len(), "saved initrd layer");
            }
            MEDIA_TYPE_ROOTFS => {
                let dest = asset_dir.join("rootfs.squashfs");
                tokio::fs::write(&dest, &layer.data)
                    .await
                    .map_err(|e| BuildError::new(format!("write rootfs.squashfs: {e}")))?;
                info!(
                    bytes = layer.data.len(),
                    "saved rootfs layer as rootfs.squashfs"
                );
            }
            other if other.starts_with("application/vnd.katana.") => {
                let dest = asset_dir.join("katana-artifact.bin");
                tokio::fs::write(&dest, &layer.data).await.map_err(|e| {
                    BuildError::new(format!("write generic Katana artifact layer: {e}"))
                })?;
                info!(
                    media_type = %other,
                    bytes = layer.data.len(),
                    path = %dest.display(),
                    "saved generic Katana binary layer"
                );
            }
            other => {
                extract_tar_layer(other, &layer.data, asset_dir).await?;
            }
        }
    }

    Ok(())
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
