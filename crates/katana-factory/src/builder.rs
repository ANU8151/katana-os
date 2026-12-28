use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::info;

use crate::models::{BootModel, BuildError, BuildImageResponse, Schematic};

const FACTORY_ASSET_DIR: &str = "build/_factory/assets";
const DEFAULT_BASE_IMAGE_TEMPLATE: &str = "ghcr.io/anu8151/katana:{version}";
const SYSTEMD_BOOTLOADER_NAMES: &[&str] = &["systemd-bootx64.efi", "BOOTX64.EFI"];
const SYSTEMD_BOOTLOADER_SYSTEM_PATHS: &[&str] = &[
    "/usr/lib/systemd/boot/efi/systemd-bootx64.efi",
    "/usr/lib/systemd/boot/efi/BOOTX64.EFI",
    "/usr/lib/systemd/boot/efi/systemd-bootx64.efi.signed",
    "/usr/lib/systemd/boot/efi/BOOTX64.EFI.signed",
];
const UKI_STUB_NAMES: &[&str] = &["linuxx64.efi.stub"];
const UKI_STUB_SYSTEM_PATHS: &[&str] = &[
    "/usr/lib/systemd/boot/efi/linuxx64.efi.stub",
    "/usr/lib/gummiboot/linuxx64.efi.stub",
    "/usr/lib/efi/linuxx64.efi.stub",
];
const KATANA_LOADER_MUSL_BINARY: &str = "target/x86_64-unknown-linux-musl/release/katana-loader";
const TEMP_KATANA_LOADER_MUSL_BINARY: &str =
    "/tmp/katana-os-target/x86_64-unknown-linux-musl/release/katana-loader";
const INITRD_INIT_PATHS: &[&str] = &["init", "utoy/utoy"];

pub async fn build_image(
    id: &str,
    format: &str,
    schematic: &Schematic,
) -> Result<BuildImageResponse, BuildError> {
    if schematic.boot_model != BootModel::UkiV1 {
        return Err(BuildError::new(
            "unsupported boot model; factory only emits uki-v1 images",
        ));
    }
    let workspace = workspace_root();
    let factory_dir = workspace.join("build/_factory");
    let schematic_dir = factory_dir.join("schematics");
    let artifact_dir = workspace.join("build/dist");
    let asset_dir = workspace.join(FACTORY_ASSET_DIR);
    let work_root = factory_dir.join("work");
    ensure_dir(&schematic_dir).await?;
    ensure_dir(&artifact_dir).await?;
    ensure_dir(&work_root).await?;
    let _work_dir_guard = tempfile::Builder::new()
        .prefix(&format!("katana-factory-{id}-"))
        .tempdir_in(&work_root)
        .map_err(|e| BuildError::new(format!("create temporary build directory: {e}")))?;
    let work_dir = _work_dir_guard.path().to_path_buf();

    let schematic_path = schematic_dir.join(format!("{id}.json"));
    let schematic_json = serde_json::to_vec_pretty(schematic)
        .map_err(|e| BuildError::new(format!("serialize schematic: {e}")))?;
    tokio::fs::write(&schematic_path, schematic_json)
        .await
        .map_err(|e| BuildError::new(format!("write schematic: {e}")))?;

    let source_asset_dir = resolve_asset_dir(schematic, &asset_dir, &work_dir).await?;
    let resolved_asset_dir =
        materialize_extensions(schematic, &source_asset_dir, &work_dir).await?;

    let artifact_path = match format {
        "iso" => assemble_iso(id, schematic, &resolved_asset_dir, &work_dir, &artifact_dir).await?,
        "secureboot-iso" => {
            assemble_secureboot_iso(id, schematic, &resolved_asset_dir, &work_dir, &artifact_dir)
                .await?
        }
        "kernel" => {
            copy_cached_asset(
                &resolved_asset_dir,
                &artifact_dir.join(format!("katana-custom-{id}-vmlinuz")),
                &["vmlinuz", "kernel", "bzImage"],
            )
            .await?
        }
        "initramfs" | "initrd" => {
            let initrd_path = work_dir.join("katana-custom.initrd");
            assemble_initrd(schematic, &resolved_asset_dir, &initrd_path, &work_dir).await?;
            let output_path = artifact_dir.join(format!("katana-custom-{id}.initrd"));
            tokio::fs::copy(&initrd_path, &output_path)
                .await
                .map_err(|e| {
                    BuildError::new(format!(
                        "copy initrd {} -> {}: {e}",
                        initrd_path.display(),
                        output_path.display()
                    ))
                })?;
            output_path
        }
        "initramfs-xz" => {
            let initrd_path = work_dir.join("katana-custom.initrd");
            assemble_initrd(schematic, &resolved_asset_dir, &initrd_path, &work_dir).await?;
            let output_path = artifact_dir.join(format!("katana-custom-{id}.initrd.xz"));
            compress_xz(&initrd_path, &output_path).await?;
            output_path
        }
        "installer" | "installer-oci" => {
            assemble_installer_bundle(id, schematic, &resolved_asset_dir, &artifact_dir).await?
        }
        "uki" => {
            assemble_iso(id, schematic, &resolved_asset_dir, &work_dir, &artifact_dir).await?;
            let source = work_dir.join("iso-build/katana.efi");
            let output = artifact_dir.join(format!("katana-custom-{id}.efi"));
            tokio::fs::copy(&source, &output)
                .await
                .map_err(|e| BuildError::new(format!("copy generated UKI: {e}")))?;
            output
        }
        "secureboot-uki" => {
            assemble_iso(id, schematic, &resolved_asset_dir, &work_dir, &artifact_dir).await?;
            let source = work_dir.join("iso-build/katana.efi");
            let output = artifact_dir.join(format!("katana-custom-{id}-secureboot.efi"));
            sign_secureboot_efi(&source, &output).await?;
            output
        }
        "pxe" => {
            let output = artifact_dir.join(format!("katana-custom-{id}-pxe.tar"));
            assemble_pxe_bundle(schematic, &resolved_asset_dir, &work_dir, &output).await?;
            output
        }
        "raw" | "raw-disk" => {
            assemble_raw_disk(id, &resolved_asset_dir, &work_dir, &artifact_dir).await?
        }
        "raw-xz" => {
            let raw = assemble_raw_disk(id, &resolved_asset_dir, &work_dir, &artifact_dir).await?;
            let output = artifact_dir.join(format!("katana-custom-{id}.raw.xz"));
            compress_xz(&raw, &output).await?;
            output
        }
        "raw-tar-gz" => {
            let raw = assemble_raw_disk(id, &resolved_asset_dir, &work_dir, &artifact_dir).await?;
            let output = artifact_dir.join(format!("katana-custom-{id}.raw.tar.gz"));
            compress_tar_gz(&raw, &output).await?;
            output
        }
        other => {
            return Err(BuildError::new(format!(
                "unsupported image format {other}; supported formats: iso, uki, pxe, raw, installer-oci, kernel, initramfs"
            )));
        }
    };
    write_factory_attestation(
        id,
        &schematic.base_version,
        &schematic.architecture,
        &schematic.platform,
        format,
        &artifact_path,
    )
    .await?;

    Ok(BuildImageResponse {
        id: id.to_string(),
        format: format.to_string(),
        artifact_path: artifact_path.display().to_string(),
        schematic_path: schematic_path.display().to_string(),
    })
}

async fn assemble_secureboot_iso(
    id: &str,
    schematic: &Schematic,
    asset_dir: &Path,
    work_dir: &Path,
    artifact_dir: &Path,
) -> Result<PathBuf, BuildError> {
    let unsigned = assemble_iso(id, schematic, asset_dir, work_dir, artifact_dir).await?;
    let build_dir = work_dir.join("iso-build");
    let rebuilt = crate::iso::build_secureboot_iso(&build_dir, &schematic.architecture).await?;
    tokio::fs::copy(&rebuilt, &unsigned)
        .await
        .map_err(|error| BuildError::new(format!("publish Secure Boot ISO: {error}")))?;
    Ok(unsigned)
}

async fn sign_secureboot_efi(source: &Path, destination: &Path) -> Result<(), BuildError> {
    let key = std::env::var("KATANA_FACTORY_SECUREBOOT_SIGNING_KEY")
        .map_err(|_| BuildError::new("KATANA_FACTORY_SECUREBOOT_SIGNING_KEY is required"))?;
    let certificate = std::env::var("KATANA_FACTORY_SECUREBOOT_SIGNING_CERT")
        .map_err(|_| BuildError::new("KATANA_FACTORY_SECUREBOOT_SIGNING_CERT is required"))?;
    let output = tokio::process::Command::new("sbsign")
        .args(["--key", &key, "--cert", &certificate, "--output"])
        .arg(destination)
        .arg(source)
        .output()
        .await
        .map_err(|error| BuildError::new(format!("execute sbsign: {error}")))?;
    if !output.status.success() {
        return Err(BuildError::new(format!(
            "sbsign failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    info!(efi = %destination.display(), "signed Secure Boot EFI payload");
    Ok(())
}

async fn compress_xz(source: &Path, destination: &Path) -> Result<(), BuildError> {
    let source = source.to_path_buf();
    let destination = destination.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let output = std::fs::File::create(&destination)
            .map_err(|e| BuildError::new(format!("create {}: {e}", destination.display())))?;
        let status = std::process::Command::new("xz")
            .args(["-c", "-T0"])
            .arg(&source)
            .stdout(output)
            .status()
            .map_err(|e| BuildError::new(format!("execute xz: {e}")))?;
        if !status.success() {
            return Err(BuildError::new(format!(
                "xz compression failed with {status}"
            )));
        }
        Ok(())
    })
    .await
    .map_err(|e| BuildError::new(format!("join xz compression task: {e}")))?
}

async fn compress_tar_gz(source: &Path, destination: &Path) -> Result<(), BuildError> {
    let source = source.to_path_buf();
    let destination = destination.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::create(&destination)
            .map_err(|e| BuildError::new(format!("create {}: {e}", destination.display())))?;
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut archive = tar::Builder::new(encoder);
        archive
            .append_path_with_name(&source, "disk.raw")
            .map_err(|e| BuildError::new(format!("archive {}: {e}", source.display())))?;
        archive
            .into_inner()
            .map_err(|e| BuildError::new(format!("finish gzip archive: {e}")))?
            .finish()
            .map_err(|e| BuildError::new(format!("finish gzip stream: {e}")))?;
        Ok(())
    })
    .await
    .map_err(|e| BuildError::new(format!("join gzip archive task: {e}")))?
}

const ATTESTATION_SCHEMA: &str = "katana.io/factory-attestation/v1alpha1";

#[derive(Deserialize, Serialize)]
pub(crate) struct FactoryAttestation {
    schema_version: String,
    schematic_id: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    architecture: String,
    #[serde(default)]
    platform: String,
    format: String,
    artifact: katana_common::installer_artifact::PayloadDigest,
}

impl FactoryAttestation {
    pub fn digest_for(
        &self,
        id: &str,
        schematic: &Schematic,
        format: &str,
    ) -> Result<String, BuildError> {
        if self.schema_version != ATTESTATION_SCHEMA
            || self.schematic_id != id
            || self.version != schematic.base_version
            || self.architecture != schematic.architecture
            || self.platform != schematic.platform
            || self.format != format
        {
            return Err(BuildError::new(format!(
                "signed factory attestation does not match requested {id} {} {} {} {format}",
                schematic.base_version, schematic.architecture, schematic.platform
            )));
        }
        Ok(format!("sha256:{}", self.artifact.sha256))
    }
}

pub async fn verify_factory_artifact(
    artifact_path: &Path,
) -> Result<FactoryAttestation, BuildError> {
    info!(
        artifact = %artifact_path.display(),
        "verifying signed factory artifact"
    );
    let bytes = tokio::fs::read(format!("{}.attestation.json", artifact_path.display()))
        .await
        .map_err(|e| BuildError::new(format!("read factory attestation: {e}")))?;
    let attestation: FactoryAttestation = serde_json::from_slice(&bytes)
        .map_err(|e| BuildError::new(format!("parse factory attestation: {e}")))?;
    let signature =
        tokio::fs::read_to_string(format!("{}.attestation.ed25519", artifact_path.display()))
            .await
            .map_err(|e| BuildError::new(format!("read factory attestation signature: {e}")))?;
    let public_key = match std::env::var("KATANA_FACTORY_VERIFY_PUBLIC_KEY_HEX") {
        Ok(key) => key,
        Err(_) => {
            let signing_key = std::env::var("KATANA_FACTORY_SIGNING_KEY_HEX").map_err(|_| {
                BuildError::new(
                    "KATANA_FACTORY_VERIFY_PUBLIC_KEY_HEX is required to verify served artifacts",
                )
            })?;
            katana_common::installer_artifact::public_key_hex(&signing_key)
                .map_err(|e| BuildError::new(format!("derive factory verification key: {e}")))?
        }
    };
    katana_common::installer_artifact::verify_bytes(&bytes, &signature, &public_key)
        .map_err(|e| BuildError::new(format!("verify factory attestation signature: {e}")))?;
    let actual = digest_factory_artifact(artifact_path, "digest served factory output").await?;
    if actual != attestation.artifact {
        return Err(BuildError::new(
            "factory cached artifact differs from its signed attestation",
        ));
    }
    verify_cosign_blob(artifact_path).await?;
    info!(
        artifact = %artifact_path.display(),
        bytes = actual.size,
        sha256 = %actual.sha256,
        "verified signed factory artifact"
    );
    Ok(attestation)
}

async fn digest_factory_artifact(
    artifact_path: &Path,
    context: &'static str,
) -> Result<katana_common::installer_artifact::PayloadDigest, BuildError> {
    let artifact_path = artifact_path.to_path_buf();
    info!(
        artifact = %artifact_path.display(),
        "digesting factory artifact"
    );
    tokio::task::spawn_blocking(move || {
        katana_common::installer_artifact::digest_file(&artifact_path)
            .map_err(|e| BuildError::new(format!("{context}: {e}")))
    })
    .await
    .map_err(|e| BuildError::new(format!("join factory artifact digest task: {e}")))?
}

pub(crate) async fn write_factory_attestation(
    id: &str,
    version: &str,
    architecture: &str,
    platform: &str,
    format: &str,
    artifact_path: &Path,
) -> Result<(), BuildError> {
    let key = std::env::var("KATANA_FACTORY_SIGNING_KEY_HEX").map_err(|_| {
        BuildError::new("KATANA_FACTORY_SIGNING_KEY_HEX is required to sign factory output")
    })?;
    let attestation = FactoryAttestation {
        schema_version: ATTESTATION_SCHEMA.into(),
        schematic_id: id.into(),
        version: version.into(),
        architecture: architecture.into(),
        platform: platform.into(),
        format: format.into(),
        artifact: digest_factory_artifact(artifact_path, "digest factory output").await?,
    };
    let bytes = serde_json::to_vec(&attestation)
        .map_err(|e| BuildError::new(format!("serialize factory attestation: {e}")))?;
    let signature = katana_common::installer_artifact::sign_bytes(&bytes, &key)
        .map_err(|e| BuildError::new(format!("sign factory output: {e}")))?;
    tokio::fs::write(
        format!("{}.attestation.json", artifact_path.display()),
        &bytes,
    )
    .await
    .map_err(|e| BuildError::new(format!("write factory attestation: {e}")))?;
    tokio::fs::write(
        format!("{}.attestation.ed25519", artifact_path.display()),
        signature,
    )
    .await
    .map_err(|e| BuildError::new(format!("write factory attestation signature: {e}")))?;
    sign_cosign_blob(artifact_path).await?;
    info!(
        artifact = %artifact_path.display(),
        bytes = attestation.artifact.size,
        sha256 = %attestation.artifact.sha256,
        "wrote signed factory attestation"
    );
    Ok(())
}

async fn sign_cosign_blob(artifact_path: &Path) -> Result<(), BuildError> {
    let Ok(key) = std::env::var("KATANA_FACTORY_COSIGN_SIGNING_KEY") else {
        return Ok(());
    };
    if key.trim().is_empty() {
        return Err(BuildError::new(
            "KATANA_FACTORY_COSIGN_SIGNING_KEY must not be empty when configured",
        ));
    }
    let signature = format!("{}.cosign.sig", artifact_path.display());
    let output = tokio::process::Command::new("cosign")
        .args(["sign-blob", "--yes", "--key"])
        .arg(key)
        .args(["--output-signature", &signature])
        .arg(artifact_path)
        .output()
        .await
        .map_err(|e| BuildError::new(format!("execute cosign sign-blob: {e}")))?;
    if !output.status.success() {
        return Err(BuildError::new(format!(
            "cosign sign-blob failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    info!(artifact = %artifact_path.display(), "cosign signed factory output blob");
    Ok(())
}

async fn verify_cosign_blob(artifact_path: &Path) -> Result<(), BuildError> {
    let Ok(key) = std::env::var("KATANA_FACTORY_COSIGN_SIGNING_PUBLIC_KEY_FILE") else {
        return Ok(());
    };
    if key.trim().is_empty() {
        return Err(BuildError::new(
            "KATANA_FACTORY_COSIGN_SIGNING_PUBLIC_KEY_FILE must not be empty when configured",
        ));
    }
    let signature = format!("{}.cosign.sig", artifact_path.display());
    let output = tokio::process::Command::new("cosign")
        .args(["verify-blob", "--key"])
        .arg(key)
        .args(["--signature", &signature])
        .arg(artifact_path)
        .output()
        .await
        .map_err(|e| BuildError::new(format!("execute cosign verify-blob: {e}")))?;
    if !output.status.success() {
        return Err(BuildError::new(format!(
            "cosign verify-blob failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    info!(artifact = %artifact_path.display(), "cosign verified factory output blob");
    Ok(())
}

async fn resolve_asset_dir(
    schematic: &Schematic,
    local_asset_dir: &Path,
    work_dir: &Path,
) -> Result<PathBuf, BuildError> {
    if std::env::var("KATANA_FACTORY_LOCAL_MODE").as_deref() == Ok("1") {
        info!(
            asset_dir = %local_asset_dir.display(),
            "KATANA_FACTORY_LOCAL_MODE=1; using local factory assets"
        );
        validate_asset_dir(local_asset_dir, schematic).await?;
        return Ok(local_asset_dir.to_path_buf());
    }

    if let Some(oci_src) = schematic.oci_src.as_deref() {
        crate::registry::verify_cosign_reference(oci_src).await?;
        let asset_dir = work_dir.join("oci-assets");
        reset_dir(&asset_dir).await?;
        crate::registry::pull_katana_oci_assets(oci_src, &asset_dir).await?;
        validate_asset_dir(&asset_dir, schematic).await?;
        info!(
            oci_src = %oci_src,
            asset_dir = %asset_dir.display(),
            "Katana boot assets ready from OCI source"
        );
        return Ok(asset_dir);
    }

    pull_oci_assets(schematic, work_dir).await
}

async fn pull_oci_assets(schematic: &Schematic, work_dir: &Path) -> Result<PathBuf, BuildError> {
    let base_version = schematic.base_version.trim();
    let base_version = if base_version.is_empty() {
        "latest"
    } else {
        base_version
    };
    let (image_ref, image_source) = match std::env::var("KATANA_FACTORY_BASE_IMAGE") {
        Ok(image_ref) if !image_ref.trim().is_empty() => (image_ref, "KATANA_FACTORY_BASE_IMAGE"),
        _ => (DEFAULT_BASE_IMAGE_TEMPLATE.to_string(), "default"),
    };
    let image_ref = image_ref.replace("{version}", base_version);
    let layer_dir = work_dir.join("oci-layers");
    let asset_dir = work_dir.join("oci-assets");
    reset_dir(&layer_dir).await?;
    reset_dir(&asset_dir).await?;

    info!(
        image = %image_ref,
        image_source = %image_source,
        base_version = %base_version,
        "pulling Katana base artifacts from OCI registry"
    );
    crate::registry::verify_cosign_reference(&image_ref).await?;

    let layers = crate::registry::pull_oci_layers(
        &image_ref,
        &[
            crate::registry::MEDIA_TYPE_KERNEL,
            crate::registry::MEDIA_TYPE_INITRD,
            crate::registry::MEDIA_TYPE_ROOTFS,
            crate::registry::MEDIA_TYPE_SYSTEMD_BOOT_EFI,
            crate::registry::MEDIA_TYPE_UKI_STUB,
            crate::registry::MEDIA_TYPE_VERITY,
            crate::registry::MEDIA_TYPE_VERITY_PARAMS,
            crate::registry::MEDIA_TYPE_INSTALLER_MANIFEST,
            crate::registry::MEDIA_TYPE_INSTALLER_SIGNATURE,
            "application/vnd.oci.image.layer.v1.tar",
            "application/vnd.oci.image.layer.v1.tar+gzip",
            "application/vnd.docker.image.rootfs.diff.tar.gzip",
        ],
        &layer_dir,
    )
    .await
    .map_err(|e| BuildError::new(format!("pull OCI image {image_ref}: {}", e.message)))?;

    for (idx, pulled) in layers.iter().enumerate() {
        let suffix = if pulled.media_type.ends_with("+gzip") || pulled.media_type.ends_with(".gzip")
        {
            "tar.gz"
        } else if pulled.media_type.starts_with("application/vnd.katana.") {
            "bin"
        } else {
            "tar"
        };
        let layer_path = layer_dir.join(format!("layer-{idx}.{suffix}"));
        tokio::fs::copy(&pulled.path, &layer_path)
            .await
            .map_err(|e| {
                BuildError::new(format!("write OCI layer {}: {e}", layer_path.display()))
            })?;
        let output_path = process_oci_layer(pulled, &asset_dir).await?;
        info!(
            media_type = %pulled.media_type,
            digest = %pulled.digest,
            declared_mb = crate::registry::layer_mb(pulled.declared_size.max(0) as u64),
            size_mb = crate::registry::layer_mb(pulled.downloaded_size),
            raw_layer_file = %layer_path.display(),
            output = %output_path.display(),
            "successfully pulled layer into factory asset"
        );
    }

    validate_asset_dir(&asset_dir, schematic).await?;
    info!(
        image = %image_ref,
        asset_dir = %asset_dir.display(),
        "OCI base artifacts ready"
    );
    Ok(asset_dir)
}

async fn validate_asset_dir(asset_dir: &Path, schematic: &Schematic) -> Result<(), BuildError> {
    find_asset(asset_dir, &["vmlinuz", "kernel", "bzImage"]).await?;
    find_asset(asset_dir, &["rootfs.squashfs"]).await?;
    find_asset(asset_dir, &["initrd", "katana.initrd", "base.initrd"]).await?;
    for filename in [
        "rootfs.squashfs.verity",
        "verity.params",
        katana_common::installer_artifact::MANIFEST_FILE,
        katana_common::installer_artifact::SIGNATURE_FILE,
        "systemd-bootx64.efi",
        "linuxx64.efi.stub",
    ] {
        let path = find_asset(asset_dir, &[filename]).await?;
        ensure_asset_readable(&path).await?;
    }
    let public_key = std::env::var("KATANA_FACTORY_TRUSTED_PUBLIC_KEY_HEX").map_err(|_| {
        BuildError::new(
            "KATANA_FACTORY_TRUSTED_PUBLIC_KEY_HEX is required to verify factory OCI input",
        )
    })?;
    let manifest = katana_common::installer_artifact::verify_payload_dir(asset_dir, &public_key)
        .map_err(|e| BuildError::new(format!("verify signed factory OCI input: {e}")))?;
    for requested in &schematic.customization.system_extensions {
        let extension = manifest
            .extensions
            .iter()
            .find(|extension| extension.name == *requested)
            .ok_or_else(|| {
                BuildError::new(format!(
                    "system extension {requested} is not present in the signed installer catalog"
                ))
            })?;
        if extension.compatible_version != schematic.base_version {
            return Err(BuildError::new(format!(
                "system extension {requested} is compatible with {}, not requested base version {}",
                extension.compatible_version, schematic.base_version
            )));
        }
    }
    Ok(())
}

async fn ensure_asset_readable(path: &Path) -> Result<(), BuildError> {
    tokio::fs::File::open(path).await.map_err(|error| {
        BuildError::new(format!(
            "factory asset {} is not readable: {error}; regenerate local assets with `make -C build factory-assets`",
            path.display()
        ))
    })?;
    Ok(())
}

async fn materialize_extensions(
    schematic: &Schematic,
    source_asset_dir: &Path,
    work_dir: &Path,
) -> Result<PathBuf, BuildError> {
    if schematic.customization.system_extensions.is_empty() {
        return Ok(source_asset_dir.to_path_buf());
    }
    let manifest: katana_common::installer_artifact::InstallerManifest = serde_json::from_slice(
        &tokio::fs::read(source_asset_dir.join(katana_common::installer_artifact::MANIFEST_FILE))
            .await
            .map_err(|e| BuildError::new(format!("read extension source manifest: {e}")))?,
    )
    .map_err(|e| BuildError::new(format!("parse extension source manifest: {e}")))?;
    let selected = schematic
        .customization
        .system_extensions
        .iter()
        .map(|name| {
            manifest
                .extensions
                .iter()
                .find(|extension| extension.name == *name)
                .cloned()
                .ok_or_else(|| BuildError::new(format!("extension {name} missing from catalog")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let composed_assets = work_dir.join("composed-assets");
    reset_dir(&composed_assets).await?;
    copy_directory(source_asset_dir, &composed_assets).await?;
    let root_dir = work_dir.join("extension-rootfs");
    reset_dir(&root_dir).await?;
    let extension_overlay = work_dir.join("extension-overlay");
    reset_dir(&extension_overlay).await?;
    let squashfs = composed_assets.join("rootfs.squashfs");
    let extract = tokio::process::Command::new("unsquashfs")
        .args(["-no-progress", "-d"])
        .arg(&root_dir)
        .arg(&squashfs)
        .output()
        .await
        .map_err(|e| BuildError::new(format!("execute unsquashfs for extensions: {e}")))?;
    if !extract.status.success() {
        return Err(BuildError::new(format!(
            "extract rootfs for extension composition: {}",
            String::from_utf8_lossy(&extract.stderr).trim()
        )));
    }
    for extension in &selected {
        apply_extension_overlay(extension, &extension_overlay, work_dir).await?;
    }
    copy_directory(&extension_overlay, &root_dir).await?;
    let status_dir = root_dir.join("usr/lib/katana/extensions");
    ensure_dir(&status_dir).await?;
    let status_bytes = serde_json::to_vec_pretty(&selected)
        .map_err(|e| BuildError::new(format!("serialize installed extensions: {e}")))?;
    tokio::fs::write(status_dir.join("installed.json"), &status_bytes)
        .await
        .map_err(|e| BuildError::new(format!("write installed extension status: {e}")))?;
    tokio::fs::write(
        composed_assets.join("extensions-installed.json"),
        status_bytes,
    )
    .await
    .map_err(|e| BuildError::new(format!("stage initrd extension status: {e}")))?;
    normalize_initrd_entrypoint(
        &composed_assets.join("initrd"),
        work_dir,
        Some(&composed_assets.join("extensions-installed.json")),
        Some(&extension_overlay),
    )
    .await?;
    let rebuilt = composed_assets.join("rootfs.squashfs.composed");
    let output = tokio::process::Command::new("mksquashfs")
        .arg(&root_dir)
        .arg(&rebuilt)
        .args(["-noappend", "-no-progress"])
        .output()
        .await
        .map_err(|e| BuildError::new(format!("execute mksquashfs for extensions: {e}")))?;
    if !output.status.success() {
        return Err(BuildError::new(format!(
            "compose extension rootfs: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    tokio::fs::rename(&rebuilt, &squashfs)
        .await
        .map_err(|e| BuildError::new(format!("install composed rootfs: {e}")))?;
    regenerate_verity(&composed_assets).await?;
    info!(
        extensions = selected.len(),
        rootfs = %squashfs.display(),
        "materialized verified extension OCI overlays into generated rootfs"
    );
    Ok(composed_assets)
}

async fn apply_extension_overlay(
    extension: &katana_common::installer_artifact::ExtensionArtifact,
    target_root: &Path,
    work_dir: &Path,
) -> Result<(), BuildError> {
    let reference: oci_distribution::Reference = extension
        .image
        .parse()
        .map_err(|e| BuildError::new(format!("parse extension image {}: {e}", extension.image)))?;
    crate::registry::verify_cosign_reference(&extension.image).await?;
    let client = oci_distribution::client::Client::default();
    let (_, digest) = client
        .pull_image_manifest(&reference, &crate::registry::registry_auth())
        .await
        .map_err(|e| {
            BuildError::new(format!("pull extension manifest {}: {e}", extension.image))
        })?;
    if digest != extension.digest {
        return Err(BuildError::new(format!(
            "extension {} resolved to {}, signed catalog requires {}",
            extension.name, digest, extension.digest
        )));
    }
    let layer_dir = work_dir
        .join("extension-layers")
        .join(hex_sha256(extension.name.as_bytes()));
    reset_dir(&layer_dir).await?;
    let layers = crate::registry::pull_oci_layers(
        &extension.image,
        &[
            "application/vnd.oci.image.layer.v1.tar",
            "application/vnd.oci.image.layer.v1.tar+gzip",
            "application/vnd.docker.image.rootfs.diff.tar",
            "application/vnd.docker.image.rootfs.diff.tar.gzip",
        ],
        &layer_dir,
    )
    .await?;
    for layer in &layers {
        extract_oci_layer(layer, target_root).await?;
    }
    info!(extension = %extension.name, image = %extension.image, "composed extension OCI filesystem overlay");
    Ok(())
}

async fn regenerate_verity(asset_dir: &Path) -> Result<(), BuildError> {
    let rootfs = asset_dir.join("rootfs.squashfs");
    let tree = asset_dir.join("rootfs.squashfs.verity");
    let _ = tokio::fs::remove_file(&tree).await;
    let output = tokio::process::Command::new("veritysetup")
        .arg("format")
        .arg(&rootfs)
        .arg(&tree)
        .output()
        .await
        .map_err(|e| BuildError::new(format!("execute veritysetup for composed rootfs: {e}")))?;
    if !output.status.success() {
        return Err(BuildError::new(format!(
            "generate extension rootfs verity tree: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let value = |prefix: &str| {
        text.lines()
            .find_map(|line| line.trim().strip_prefix(prefix))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| BuildError::new(format!("veritysetup output missing {prefix}")))
    };
    tokio::fs::write(
        asset_dir.join("verity.params"),
        format!(
            "DATA_BLOCKS={}\nHASH_START=1\nROOT_HASH={}\nSALT={}\n",
            value("Data blocks:")?,
            value("Root hash:")?,
            value("Salt:")?,
        ),
    )
    .await
    .map_err(|e| BuildError::new(format!("write composed verity parameters: {e}")))
}

async fn process_oci_layer(
    layer: &crate::registry::PulledLayer,
    target_dir: &Path,
) -> Result<PathBuf, BuildError> {
    match katana_layer_filename(&layer.media_type) {
        Some(filename) => {
            let dest = target_dir.join(filename);
            tokio::fs::copy(&layer.path, &dest).await.map_err(|e| {
                BuildError::new(format!(
                    "write Katana OCI layer {} to {}: {e}",
                    layer.media_type,
                    dest.display()
                ))
            })?;
            info!(
                media_type = %layer.media_type,
                bytes = layer.downloaded_size,
                path = %dest.display(),
                "saved Katana binary OCI layer"
            );
            Ok(dest)
        }
        None => {
            extract_oci_layer(layer, target_dir).await?;
            Ok(target_dir.to_path_buf())
        }
    }
}

fn katana_layer_filename(media_type: &str) -> Option<&'static str> {
    match media_type {
        crate::registry::MEDIA_TYPE_KERNEL => Some("vmlinuz"),
        crate::registry::MEDIA_TYPE_INITRD => Some("initrd"),
        crate::registry::MEDIA_TYPE_ROOTFS => Some("rootfs.squashfs"),
        crate::registry::MEDIA_TYPE_SYSTEMD_BOOT_EFI => Some("systemd-bootx64.efi"),
        crate::registry::MEDIA_TYPE_UKI_STUB => Some("linuxx64.efi.stub"),
        crate::registry::MEDIA_TYPE_VERITY => Some("rootfs.squashfs.verity"),
        crate::registry::MEDIA_TYPE_VERITY_PARAMS => Some("verity.params"),
        crate::registry::MEDIA_TYPE_INSTALLER_MANIFEST => {
            Some(katana_common::installer_artifact::MANIFEST_FILE)
        }
        crate::registry::MEDIA_TYPE_INSTALLER_SIGNATURE => {
            Some(katana_common::installer_artifact::SIGNATURE_FILE)
        }
        other if other.starts_with("application/vnd.katana.") => Some("katana-artifact.bin"),
        _ => None,
    }
}

async fn assemble_installer_bundle(
    id: &str,
    schematic: &Schematic,
    asset_dir: &Path,
    artifact_dir: &Path,
) -> Result<PathBuf, BuildError> {
    let output = artifact_dir.join(format!("katana-installer-{id}.tar"));
    let image_tag = id.to_string();
    let version = schematic.base_version.clone();
    let architecture = schematic.architecture.clone();
    let platform = schematic.platform.clone();
    let requested_extensions = schematic.customization.system_extensions.clone();
    let provenance_source = schematic
        .oci_src
        .clone()
        .unwrap_or_else(|| "local-factory-assets".to_string());
    let signing_key = std::env::var("KATANA_FACTORY_SIGNING_KEY_HEX").map_err(|_| {
        BuildError::new("KATANA_FACTORY_SIGNING_KEY_HEX is required to sign installer OCI output")
    })?;
    let source = asset_dir.to_path_buf();
    let destination = output.clone();
    tokio::task::spawn_blocking(move || {
        let source_manifest: katana_common::installer_artifact::InstallerManifest =
            serde_json::from_slice(
                &std::fs::read(source.join(katana_common::installer_artifact::MANIFEST_FILE))
                    .map_err(|e| BuildError::new(format!("read source installer manifest: {e}")))?,
            )
            .map_err(|e| BuildError::new(format!("parse source installer manifest: {e}")))?;
        let extensions = requested_extensions
            .iter()
            .map(|name| {
                source_manifest
                    .extensions
                    .iter()
                    .find(|extension| extension.name == *name)
                    .cloned()
                    .ok_or_else(|| BuildError::new(format!("missing signed extension {name}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let installer_manifest =
            katana_common::installer_artifact::InstallerManifest::from_payload_dir(
                &source,
                image_tag.clone(),
                version,
                architecture,
                platform,
                extensions,
            )
            .map_err(|e| BuildError::new(format!("build installer OCI manifest: {e}")))?
            .with_provenance(katana_common::installer_artifact::InstallerProvenance {
                schematic_sha256: image_tag.clone(),
                source: provenance_source,
                built_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs().to_string())
                    .unwrap_or_else(|_| "0".to_string()),
            });
        let signed_manifest =
            katana_common::installer_artifact::manifest_bytes(&installer_manifest)
                .map_err(|e| BuildError::new(format!("serialize installer OCI manifest: {e}")))?;
        let signed_signature =
            katana_common::installer_artifact::sign_manifest(&installer_manifest, &signing_key)
                .map_err(|e| BuildError::new(format!("sign installer OCI manifest: {e}")))?
                .into_bytes();
        let layout_root = destination
            .parent()
            .ok_or_else(|| BuildError::new("installer output has no artifact directory"))?
            .join(".factory-layout-work");
        std::fs::create_dir_all(&layout_root)
            .map_err(|e| BuildError::new(format!("create OCI layout work directory: {e}")))?;
        let layout = tempfile::Builder::new()
            .prefix("installer-layout-")
            .tempdir_in(&layout_root)
            .map_err(|e| BuildError::new(format!("create OCI layout directory: {e}")))?;
        let blobs = layout.path().join("blobs/sha256");
        std::fs::create_dir_all(&blobs)
            .map_err(|e| BuildError::new(format!("create OCI blob directory: {e}")))?;
        let write_blob = |bytes: &[u8]| -> Result<(String, u64), BuildError> {
            let digest = format!("sha256:{:x}", Sha256::digest(bytes));
            std::fs::write(blobs.join(digest.trim_start_matches("sha256:")), bytes)
                .map_err(|e| BuildError::new(format!("write OCI blob: {e}")))?;
            Ok((digest, bytes.len() as u64))
        };
        let write_file_blob = |path: &Path| -> Result<(String, u64), BuildError> {
            let mut input = std::fs::File::open(path)
                .map_err(|e| BuildError::new(format!("open OCI installer layer: {e}")))?;
            let mut staged = tempfile::NamedTempFile::new_in(&blobs)
                .map_err(|e| BuildError::new(format!("stage OCI file blob: {e}")))?;
            let mut hasher = Sha256::new();
            let mut size = 0_u64;
            let mut buffer = [0_u8; 1024 * 1024];
            loop {
                let read = input
                    .read(&mut buffer)
                    .map_err(|e| BuildError::new(format!("read OCI installer layer: {e}")))?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
                staged
                    .write_all(&buffer[..read])
                    .map_err(|e| BuildError::new(format!("write OCI installer layer: {e}")))?;
                size += read as u64;
            }
            let digest = format!("sha256:{:x}", hasher.finalize());
            staged
                .persist(blobs.join(digest.trim_start_matches("sha256:")))
                .map_err(|e| BuildError::new(format!("publish OCI file blob: {}", e.error)))?;
            Ok((digest, size))
        };
        let mut layers = Vec::new();
        for (filename, media_type) in [
            (
                "vmlinuz",
                katana_common::installer_artifact::MEDIA_TYPE_KERNEL,
            ),
            (
                "initrd",
                katana_common::installer_artifact::MEDIA_TYPE_INITRD,
            ),
            (
                "rootfs.squashfs",
                katana_common::installer_artifact::MEDIA_TYPE_ROOTFS,
            ),
            (
                "rootfs.squashfs.verity",
                katana_common::installer_artifact::MEDIA_TYPE_VERITY,
            ),
            (
                "verity.params",
                katana_common::installer_artifact::MEDIA_TYPE_VERITY_PARAMS,
            ),
            (
                "systemd-bootx64.efi",
                katana_common::installer_artifact::MEDIA_TYPE_SYSTEMD_BOOT_EFI,
            ),
            (
                "linuxx64.efi.stub",
                katana_common::installer_artifact::MEDIA_TYPE_UKI_STUB,
            ),
            (
                katana_common::installer_artifact::MANIFEST_FILE,
                katana_common::installer_artifact::MEDIA_TYPE_INSTALLER_MANIFEST,
            ),
            (
                katana_common::installer_artifact::SIGNATURE_FILE,
                katana_common::installer_artifact::MEDIA_TYPE_INSTALLER_SIGNATURE,
            ),
        ] {
            let (digest, size) = match filename {
                katana_common::installer_artifact::MANIFEST_FILE => write_blob(&signed_manifest)?,
                katana_common::installer_artifact::SIGNATURE_FILE => write_blob(&signed_signature)?,
                _ => write_file_blob(&source.join(filename))?,
            };
            layers.push(serde_json::json!({
                "mediaType": media_type,
                "digest": digest,
                "size": size,
            }));
        }
        let config = br#"{"architecture":"amd64","os":"linux"}"#;
        let (config_digest, config_size) = write_blob(config)?;
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config_size,
            },
            "layers": layers,
        }))
        .map_err(|e| BuildError::new(format!("serialize OCI manifest: {e}")))?;
        let (manifest_digest, manifest_size) = write_blob(&manifest)?;
        std::fs::write(
            layout.path().join("oci-layout"),
            "{\"imageLayoutVersion\":\"1.0.0\"}\n",
        )
        .map_err(|e| BuildError::new(format!("write oci-layout: {e}")))?;
        let index = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "manifests": [{
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": manifest_digest,
                "size": manifest_size,
                "annotations": { "org.opencontainers.image.ref.name": image_tag }
            }]
        }))
        .map_err(|e| BuildError::new(format!("serialize OCI index: {e}")))?;
        std::fs::write(layout.path().join("index.json"), index)
            .map_err(|e| BuildError::new(format!("write OCI index: {e}")))?;
        let file = std::fs::File::create(&destination)
            .map_err(|e| BuildError::new(format!("create installer OCI archive: {e}")))?;
        let mut archive = tar::Builder::new(file);
        archive
            .append_dir_all(".", layout.path())
            .map_err(|e| BuildError::new(format!("archive OCI image layout: {e}")))?;
        archive
            .finish()
            .map_err(|e| BuildError::new(format!("finish installer OCI archive: {e}")))
    })
    .await
    .map_err(|e| BuildError::new(format!("join installer bundle task: {e}")))??;
    Ok(output)
}

pub async fn publish_installer_layout(id: &str, archive: &Path) -> Result<PathBuf, BuildError> {
    verify_factory_artifact(archive).await?;
    let registry_tmp = workspace_root().join("build/_factory/registry/requests");
    ensure_dir(&registry_tmp).await?;
    let repository = tempfile::Builder::new()
        .prefix(&format!("installer-{id}-"))
        .tempdir_in(&registry_tmp)
        .map_err(|e| BuildError::new(format!("create verified OCI serving layout: {e}")))?
        .keep();
    let archive_path = archive.to_path_buf();
    let target = repository.clone();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&archive_path)
            .map_err(|e| BuildError::new(format!("open verified installer archive: {e}")))?;
        tar::Archive::new(file)
            .unpack(&target)
            .map_err(|e| BuildError::new(format!("publish installer OCI layout: {e}")))
    })
    .await
    .map_err(|e| BuildError::new(format!("join OCI publication task: {e}")))??;
    Ok(repository)
}

async fn assemble_pxe_bundle(
    schematic: &Schematic,
    asset_dir: &Path,
    work_dir: &Path,
    output: &Path,
) -> Result<(), BuildError> {
    let initrd = work_dir.join("katana-pxe.initrd");
    assemble_initrd(schematic, asset_dir, &initrd, work_dir).await?;
    let kernel = find_asset(asset_dir, &["vmlinuz", "kernel", "bzImage"]).await?;
    let output = output.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::create(&output)
            .map_err(|e| BuildError::new(format!("create PXE bundle: {e}")))?;
        let mut archive = tar::Builder::new(file);
        archive
            .append_path_with_name(kernel, "vmlinuz")
            .map_err(|e| BuildError::new(format!("append PXE kernel: {e}")))?;
        archive
            .append_path_with_name(initrd, "initrd")
            .map_err(|e| BuildError::new(format!("append PXE initrd: {e}")))?;
        archive
            .finish()
            .map_err(|e| BuildError::new(format!("finish PXE bundle: {e}")))
    })
    .await
    .map_err(|e| BuildError::new(format!("join PXE bundle task: {e}")))?
}

async fn assemble_raw_disk(
    id: &str,
    asset_dir: &Path,
    work_dir: &Path,
    artifact_dir: &Path,
) -> Result<PathBuf, BuildError> {
    for (source_names, filename) in [
        (&["vmlinuz", "kernel", "bzImage"][..], "vmlinuz"),
        (&["rootfs.squashfs"][..], "rootfs.squashfs"),
        (&["rootfs.squashfs.verity"][..], "rootfs.squashfs.verity"),
        (&["verity.params"][..], "verity.params"),
        (
            &["initrd", "katana.initrd", "base.initrd"][..],
            "katana-disk.initrd",
        ),
    ] {
        let source = find_asset(asset_dir, source_names).await?;
        tokio::fs::copy(source, work_dir.join(filename))
            .await
            .map_err(|e| BuildError::new(format!("stage raw disk asset {filename}: {e}")))?;
    }
    let layout = katana_common::disk_layout::DiskLayout::for_payload(
        tokio::fs::metadata(work_dir.join("rootfs.squashfs"))
            .await
            .map_err(|e| BuildError::new(format!("stat raw rootfs payload: {e}")))?
            .len(),
        tokio::fs::metadata(work_dir.join("rootfs.squashfs.verity"))
            .await
            .map_err(|e| BuildError::new(format!("stat raw verity payload: {e}")))?
            .len(),
    );
    tokio::fs::write(work_dir.join("disk-layout.env"), layout.shell_env())
        .await
        .map_err(|e| BuildError::new(format!("write shared raw disk layout contract: {e}")))?;
    let script = workspace_root().join("build/disk.sh");
    let build = work_dir.to_path_buf();
    let dist = artifact_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let output = std::process::Command::new("sh")
            .arg(script)
            .arg(build)
            .arg(&dist)
            .output()
            .map_err(|e| BuildError::new(format!("execute raw disk builder: {e}")))?;
        if !output.status.success() {
            return Err(BuildError::new(format!(
                "raw disk builder failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    })
    .await
    .map_err(|e| BuildError::new(format!("join raw disk builder task: {e}")))??;
    let output = artifact_dir.join(format!("katana-custom-{id}.img"));
    tokio::fs::rename(artifact_dir.join("katana-disk.img"), &output)
        .await
        .map_err(|e| BuildError::new(format!("name raw disk output: {e}")))?;
    Ok(output)
}

async fn extract_oci_layer(
    layer: &crate::registry::PulledLayer,
    target_dir: &Path,
) -> Result<(), BuildError> {
    let media_type = layer.media_type.clone();
    let layer_path = layer.path.clone();
    let target_dir = target_dir.to_path_buf();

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
            })?;
        } else if media_type.ends_with(".tar") || media_type.ends_with("v1.tar") {
            let mut archive = tar::Archive::new(file);
            archive.unpack(&target_dir).map_err(|e| {
                BuildError::new(format!(
                    "extract tar OCI layer into {}: {e}",
                    target_dir.display()
                ))
            })?;
        } else {
            return Err(BuildError::new(format!(
                "unsupported OCI layer media type {media_type}"
            )));
        }
        Ok(())
    })
    .await
    .map_err(|e| BuildError::new(format!("join OCI layer extraction task: {e}")))?
}

async fn assemble_iso(
    id: &str,
    schematic: &Schematic,
    asset_dir: &Path,
    work_dir: &Path,
    artifact_dir: &Path,
) -> Result<PathBuf, BuildError> {
    let kernel_src = find_asset(asset_dir, &["vmlinuz", "kernel", "bzImage"]).await?;
    let rootfs_src = find_asset(asset_dir, &["rootfs.squashfs"]).await?;
    let verity_src = find_asset(asset_dir, &["rootfs.squashfs.verity"]).await?;
    let verity_params_src = find_asset(asset_dir, &["verity.params"]).await?;
    let bootloader_src = resolve_systemd_bootloader(asset_dir).await?;
    let uki_stub_src = resolve_uki_stub(asset_dir).await?;
    let build_dir = work_dir.join("iso-build");
    let initrd_path = build_dir.join("initrd");

    ensure_dir(&build_dir).await?;
    assemble_initrd(schematic, asset_dir, &initrd_path, work_dir).await?;
    tokio::fs::copy(&kernel_src, build_dir.join("vmlinuz"))
        .await
        .map_err(|e| BuildError::new(format!("stage build/vmlinuz for ISO: {e}")))?;
    tokio::fs::copy(&rootfs_src, build_dir.join("rootfs.squashfs"))
        .await
        .map_err(|e| BuildError::new(format!("stage build/rootfs.squashfs for ISO: {e}")))?;
    tokio::fs::copy(&verity_src, build_dir.join("rootfs.squashfs.verity"))
        .await
        .map_err(|e| BuildError::new(format!("stage build/rootfs verity for ISO: {e}")))?;
    tokio::fs::copy(&verity_params_src, build_dir.join("verity.params"))
        .await
        .map_err(|e| BuildError::new(format!("stage build/verity.params for ISO: {e}")))?;
    tokio::fs::copy(&bootloader_src, build_dir.join("systemd-bootx64.efi"))
        .await
        .map_err(|e| BuildError::new(format!("stage build/systemd-bootx64.efi for ISO: {e}")))?;
    tokio::fs::copy(&uki_stub_src, build_dir.join("linuxx64.efi.stub"))
        .await
        .map_err(|e| BuildError::new(format!("stage build/linuxx64.efi.stub for ISO: {e}")))?;
    let source_manifest: katana_common::installer_artifact::InstallerManifest =
        serde_json::from_slice(
            &tokio::fs::read(asset_dir.join(katana_common::installer_artifact::MANIFEST_FILE))
                .await
                .map_err(|e| BuildError::new(format!("read source installer manifest: {e}")))?,
        )
        .map_err(|e| BuildError::new(format!("parse source installer manifest: {e}")))?;
    let extensions = schematic
        .customization
        .system_extensions
        .iter()
        .map(|name| {
            source_manifest
                .extensions
                .iter()
                .find(|extension| extension.name == *name)
                .cloned()
                .ok_or_else(|| BuildError::new(format!("missing signed extension {name}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let signing_key = std::env::var("KATANA_FACTORY_SIGNING_KEY_HEX").map_err(|_| {
        BuildError::new("KATANA_FACTORY_SIGNING_KEY_HEX is required for offline ISO installer")
    })?;
    crate::stage_offline_installer(
        &build_dir,
        id,
        &schematic.base_version,
        &schematic.architecture,
        &schematic.platform,
        extensions,
        &signing_key,
    )
    .await
    .map_err(|e| BuildError::new(format!("stage signed offline ISO installer: {e}")))?;
    let mut cmdline =
        String::from("console=tty0 console=ttyS0 init=/init RUST_BACKTRACE=1 mds=full,nosmt");
    for arg in &schematic.customization.kernel_args {
        if !arg.trim().is_empty() {
            if arg.trim().starts_with("katana.verity_root=") {
                return Err(BuildError::new(
                    "katana.verity_root is factory-owned and cannot be overridden",
                ));
            }
            cmdline.push(' ');
            cmdline.push_str(arg.trim());
        }
    }
    let verity_params = tokio::fs::read_to_string(&verity_params_src)
        .await
        .map_err(|e| BuildError::new(format!("read verity.params for UKI cmdline: {e}")))?;
    let root_hash = verity_params
        .split_whitespace()
        .nth(2)
        .filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| {
            BuildError::new("verity.params does not contain a valid SHA-256 root hash")
        })?;
    cmdline.push_str(" katana.verity_root=");
    cmdline.push_str(root_hash);
    tokio::fs::write(build_dir.join("uki.cmdline"), cmdline)
        .await
        .map_err(|e| BuildError::new(format!("stage build/uki.cmdline for ISO: {e}")))?;

    let output_path =
        crate::iso::build_hybrid_iso_for_arch(&build_dir, &schematic.architecture).await?;
    let dist_path = artifact_dir.join(format!("katana-custom-{id}.iso"));
    publish_large_artifact(&output_path, &dist_path, "generated ISO").await?;
    Ok(dist_path)
}

async fn publish_large_artifact(
    source: &Path,
    destination: &Path,
    label: &str,
) -> Result<(), BuildError> {
    let bytes = tokio::fs::metadata(source)
        .await
        .map_err(|e| BuildError::new(format!("stat {label} {}: {e}", source.display())))?
        .len();
    info!(
        source = %source.display(),
        destination = %destination.display(),
        bytes,
        "publishing factory artifact"
    );
    let _ = tokio::fs::remove_file(destination).await;
    match tokio::fs::hard_link(source, destination).await {
        Ok(()) => {
            info!(
                source = %source.display(),
                destination = %destination.display(),
                bytes,
                method = "hard_link",
                "published factory artifact"
            );
            Ok(())
        }
        Err(link_error) => {
            info!(
                source = %source.display(),
                destination = %destination.display(),
                error = %link_error,
                "hard link unavailable; copying factory artifact"
            );
            tokio::fs::copy(source, destination)
                .await
                .map_err(|copy_error| {
                    BuildError::new(format!(
                        "copy {label} {} -> {}: {copy_error}",
                        source.display(),
                        destination.display()
                    ))
                })?;
            info!(
                source = %source.display(),
                destination = %destination.display(),
                bytes,
                method = "copy",
                "published factory artifact"
            );
            Ok(())
        }
    }
}

async fn resolve_systemd_bootloader(asset_dir: &Path) -> Result<PathBuf, BuildError> {
    if let Some(bootloader) = find_optional_asset(asset_dir, SYSTEMD_BOOTLOADER_NAMES).await? {
        info!(
            bootloader = %bootloader.display(),
            "using systemd-boot EFI executable from factory assets"
        );
        return Ok(bootloader);
    }

    if let Some(path) = env_path("KATANA_FACTORY_SYSTEMD_BOOT_EFI") {
        if is_file(&path).await? {
            info!(
                bootloader = %path.display(),
                "using systemd-boot EFI executable from KATANA_FACTORY_SYSTEMD_BOOT_EFI"
            );
            return Ok(path);
        }

        return Err(BuildError::new(format!(
            "KATANA_FACTORY_SYSTEMD_BOOT_EFI points to {}, but it is not a file",
            path.display()
        )));
    }

    for path in SYSTEMD_BOOTLOADER_SYSTEM_PATHS.iter().map(PathBuf::from) {
        if is_file(&path).await? {
            info!(
                bootloader = %path.display(),
                "using systemd-boot EFI executable from host system"
            );
            return Ok(path);
        }
    }

    Err(BuildError::new(format!(
        "missing systemd-boot EFI executable; expected one of {} in {}, \
         an OCI layer with media type {}, or set KATANA_FACTORY_SYSTEMD_BOOT_EFI to a local file",
        SYSTEMD_BOOTLOADER_NAMES.join(", "),
        asset_dir.display(),
        crate::registry::MEDIA_TYPE_SYSTEMD_BOOT_EFI
    )))
}

async fn resolve_uki_stub(asset_dir: &Path) -> Result<PathBuf, BuildError> {
    if let Some(stub) = find_optional_asset(asset_dir, UKI_STUB_NAMES).await? {
        info!(stub = %stub.display(), "using UKI stub from factory boot artifacts");
        return Ok(stub);
    }

    if let Some(path) = env_path("KATANA_FACTORY_UKI_STUB") {
        if is_file(&path).await? {
            info!(stub = %path.display(), "using UKI stub from KATANA_FACTORY_UKI_STUB");
            return Ok(path);
        }
        return Err(BuildError::new(format!(
            "KATANA_FACTORY_UKI_STUB points to {}, but it is not a file",
            path.display()
        )));
    }

    for path in UKI_STUB_SYSTEM_PATHS.iter().map(PathBuf::from) {
        if is_file(&path).await? {
            info!(stub = %path.display(), "using UKI stub from host system");
            return Ok(path);
        }
    }

    Err(BuildError::new(format!(
        "missing UKI stub; expected {} in {}, an OCI layer with media type {}, \
         or set KATANA_FACTORY_UKI_STUB to a local file",
        UKI_STUB_NAMES.join(", "),
        asset_dir.display(),
        crate::registry::MEDIA_TYPE_UKI_STUB
    )))
}

async fn assemble_initrd(
    schematic: &Schematic,
    asset_dir: &Path,
    output_path: &Path,
    work_dir: &Path,
) -> Result<(), BuildError> {
    let base_initrd = find_asset(asset_dir, &["initrd", "katana.initrd", "base.initrd"]).await?;
    let extension_status = asset_dir.join("extensions-installed.json");
    let extension_status = extension_status.exists().then_some(extension_status);

    let Some(machine_config) = schematic.machine_config.as_deref() else {
        tokio::fs::copy(&base_initrd, output_path)
            .await
            .map_err(|e| {
                BuildError::new(format!(
                    "copy base initrd to {}: {e}",
                    output_path.display()
                ))
            })?;
        normalize_initrd_entrypoint(output_path, work_dir, extension_status.as_deref(), None)
            .await?;
        return Ok(());
    };

    let config_bytes = decode_base64(machine_config)?;
    let work_dir = work_dir.to_path_buf();
    let output_path = output_path.to_path_buf();
    let repack_work_dir = work_dir.clone();
    let repack_output_path = output_path.clone();

    tokio::task::spawn_blocking(move || {
        repack_initrd_with_config(
            &base_initrd,
            &config_bytes,
            &repack_work_dir,
            &repack_output_path,
        )
    })
    .await
    .map_err(|e| BuildError::new(format!("join initrd repack task: {e}")))??;

    normalize_initrd_entrypoint(&output_path, &work_dir, extension_status.as_deref(), None).await
}

fn repack_initrd_with_config(
    base_initrd: &Path,
    config: &[u8],
    work_dir: &Path,
    output_path: &Path,
) -> Result<(), BuildError> {
    let unpack_dir = work_dir.join("initrd-unpack");

    if unpack_dir.exists() {
        std::fs::remove_dir_all(&unpack_dir).map_err(|e| {
            BuildError::new(format!(
                "remove stale unpack dir {}: {e}",
                unpack_dir.display()
            ))
        })?;
    }
    std::fs::create_dir_all(&unpack_dir)
        .map_err(|e| BuildError::new(format!("create unpack dir {}: {e}", unpack_dir.display())))?;

    info!(
        base = %base_initrd.display(),
        unpack_dir = %unpack_dir.display(),
        "extracting base initrd via gzip/zstd auto-detect | cpio -idm"
    );

    let extract = std::process::Command::new("sh")
        .arg("-c")
        .arg("(zstd -tq \"$INITRD\" 2>/dev/null && zstd -dc \"$INITRD\" || gzip -dc \"$INITRD\") | cpio -idm 2>&1")
        .env("INITRD", base_initrd)
        .current_dir(&unpack_dir)
        .output()
        .map_err(|e| BuildError::new(format!("execute initrd decompressor | cpio: {e}")))?;
    if !extract.status.success() {
        return Err(BuildError::new(format!(
            "initrd extraction failed (exit {}): {}",
            extract.status,
            String::from_utf8_lossy(&extract.stdout)
        )));
    }

    std::fs::create_dir_all(unpack_dir.join("etc-katana"))
        .map_err(|e| BuildError::new(format!("create etc-katana dir: {e}")))?;
    std::fs::write(unpack_dir.join("etc-katana/config.yaml"), config)
        .map_err(|e| BuildError::new(format!("write etc-katana/config.yaml: {e}")))?;

    install_static_loader_entrypoints(&unpack_dir)?;

    info!(
        output = %output_path.display(),
        "repacking unified initrd via find | cpio -o -H newc | zstd"
    );

    let repack = std::process::Command::new("sh")
        .arg("-c")
        .arg("find . -print0 | cpio --null -o -H newc | zstd -T0 -3 -q -o \"$OUT\"")
        .env("OUT", output_path)
        .current_dir(&unpack_dir)
        .output()
        .map_err(|e| BuildError::new(format!("execute find | cpio | zstd: {e}")))?;
    if !repack.status.success() {
        return Err(BuildError::new(format!(
            "initrd repack failed (exit {}): {}",
            repack.status,
            String::from_utf8_lossy(&repack.stderr)
        )));
    }

    let size = std::fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);
    info!(bytes = size, "unified merged initrd written");

    Ok(())
}

async fn normalize_initrd_entrypoint(
    initrd_path: &Path,
    work_dir: &Path,
    extension_status: Option<&Path>,
    extension_overlay: Option<&Path>,
) -> Result<(), BuildError> {
    let initrd_path = initrd_path.to_path_buf();
    let work_dir = work_dir.to_path_buf();
    let extension_status = extension_status.map(Path::to_path_buf);
    let extension_overlay = extension_overlay.map(Path::to_path_buf);

    tokio::task::spawn_blocking(move || {
        normalize_initrd_entrypoint_blocking(
            &initrd_path,
            &work_dir,
            extension_status.as_deref(),
            extension_overlay.as_deref(),
        )
    })
    .await
    .map_err(|e| BuildError::new(format!("join initrd entrypoint normalization task: {e}")))?
}

fn normalize_initrd_entrypoint_blocking(
    initrd_path: &Path,
    work_dir: &Path,
    extension_status: Option<&Path>,
    extension_overlay: Option<&Path>,
) -> Result<(), BuildError> {
    let unpack_dir = work_dir.join("initrd-entrypoint");
    let normalized_initrd = work_dir.join("initrd.normalized");

    if unpack_dir.exists() {
        std::fs::remove_dir_all(&unpack_dir).map_err(|e| {
            BuildError::new(format!(
                "remove stale initrd entrypoint dir {}: {e}",
                unpack_dir.display()
            ))
        })?;
    }
    std::fs::create_dir_all(&unpack_dir).map_err(|e| {
        BuildError::new(format!(
            "create initrd entrypoint dir {}: {e}",
            unpack_dir.display()
        ))
    })?;
    if normalized_initrd.exists() {
        std::fs::remove_file(&normalized_initrd).map_err(|e| {
            BuildError::new(format!(
                "remove stale normalized initrd {}: {e}",
                normalized_initrd.display()
            ))
        })?;
    }

    let extract = std::process::Command::new("sh")
        .arg("-c")
        .arg("(zstd -tq \"$INITRD\" 2>/dev/null && zstd -dc \"$INITRD\" || gzip -dc \"$INITRD\") | cpio -idm 2>&1")
        .env("INITRD", initrd_path)
        .current_dir(&unpack_dir)
        .output()
        .map_err(|e| {
            BuildError::new(format!(
                "execute initrd decompressor | cpio for initrd check: {e}"
            ))
        })?;
    if !extract.status.success() {
        return Err(BuildError::new(format!(
            "initrd entrypoint extraction failed (exit {}): {}",
            extract.status,
            String::from_utf8_lossy(&extract.stdout)
        )));
    }

    if let Some(overlay) = extension_overlay {
        copy_directory_blocking(overlay, &unpack_dir)?;
    }
    // Extension contents may not replace the trusted stage-1 loader. The
    // loader discovers and verifies the external squashfs before switching to
    // katana-machine; putting katana-machine here strands PID 1 in the tiny
    // initrd where the supervised service binaries do not exist.
    install_static_loader_entrypoints(&unpack_dir)?;
    if let Some(status) = extension_status {
        let destination = unpack_dir.join("usr/lib/katana/extensions/installed.json");
        let parent = destination
            .parent()
            .ok_or_else(|| BuildError::new("extension status path has no parent"))?;
        std::fs::create_dir_all(parent)
            .map_err(|e| BuildError::new(format!("create initrd extension status dir: {e}")))?;
        std::fs::copy(status, &destination)
            .map_err(|e| BuildError::new(format!("inject initrd extension status: {e}")))?;
    }

    let repack = std::process::Command::new("sh")
        .arg("-c")
        .arg("find . -print0 | cpio --null -o -H newc | zstd -T0 -3 -q -o \"$OUT\"")
        .env("OUT", &normalized_initrd)
        .current_dir(&unpack_dir)
        .output()
        .map_err(|e| {
            BuildError::new(format!("execute find | cpio | zstd for initrd check: {e}"))
        })?;
    if !repack.status.success() {
        return Err(BuildError::new(format!(
            "initrd entrypoint repack failed (exit {}): {}",
            repack.status,
            String::from_utf8_lossy(&repack.stderr)
        )));
    }
    verify_initrd_entrypoint_archive(&normalized_initrd)?;

    safe_move(&normalized_initrd, initrd_path)?;

    info!(
        initrd = %initrd_path.display(),
        entrypoint = "/init",
        "verified normalized initrd entrypoint"
    );

    Ok(())
}

fn safe_move(source: &Path, destination: &Path) -> Result<(), BuildError> {
    match std::fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(18) => {
            std::fs::copy(source, destination).map_err(|copy_err| {
                BuildError::new(format!(
                    "copy {} -> {} after cross-device rename failure: {copy_err}",
                    source.display(),
                    destination.display()
                ))
            })?;
            std::fs::remove_file(source).map_err(|remove_err| {
                BuildError::new(format!(
                    "remove {} after cross-device move copy: {remove_err}",
                    source.display()
                ))
            })?;
            Ok(())
        }
        Err(e) => Err(BuildError::new(format!(
            "move {} -> {}: {e}",
            source.display(),
            destination.display()
        ))),
    }
}

fn install_static_loader_entrypoints(staging_dir: &Path) -> Result<(), BuildError> {
    let binary = static_katana_loader_binary()?;
    verify_static_init_binary(&binary)?;

    for relative_path in INITRD_INIT_PATHS {
        let destination = staging_dir.join(relative_path);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                BuildError::new(format!(
                    "create initrd init parent dir {}: {e}",
                    parent.display()
                ))
            })?;
        }
        remove_existing_init_entrypoint(&destination)?;
        std::fs::copy(&binary, &destination).map_err(|e| {
            BuildError::new(format!(
                "copy static katana-loader {} -> {}: {e}",
                binary.display(),
                destination.display()
            ))
        })?;
        chmod_executable(&destination)?;
        verify_static_init_binary(&destination)?;
    }

    info!(
        source = %binary.display(),
        staging_dir = %staging_dir.display(),
        "installed trusted static katana-loader into all initrd entrypoints"
    );

    Ok(())
}

fn static_katana_loader_binary() -> Result<PathBuf, BuildError> {
    let mut candidates = Vec::new();
    if let Some(path) = env_path("KATANA_FACTORY_STATIC_LOADER") {
        candidates.push(path);
    }
    candidates.push(workspace_root().join(KATANA_LOADER_MUSL_BINARY));
    candidates.push(PathBuf::from(TEMP_KATANA_LOADER_MUSL_BINARY));

    for binary in &candidates {
        if binary.is_file() {
            info!(binary = %binary.display(), "using prebuilt static katana-loader binary");
            return Ok(binary.clone());
        }
    }

    Err(BuildError::new(format!(
        "missing prebuilt static katana-loader binary; expected KATANA_FACTORY_STATIC_LOADER or one of {}. Build katana-loader for x86_64-unknown-linux-musl before starting the factory.",
        candidates
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

fn remove_existing_init_entrypoint(path: &Path) -> Result<(), BuildError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() || metadata.file_type().is_symlink() => {
            std::fs::remove_file(path).map_err(|e| {
                BuildError::new(format!(
                    "remove existing initrd entrypoint {} before installing katana-loader: {e}",
                    path.display()
                ))
            })?;
        }
        Ok(_) => {
            return Err(BuildError::new(format!(
                "initrd entrypoint {} exists but is not replaceable as a regular file or symlink",
                path.display()
            )));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(BuildError::new(format!(
                "inspect initrd entrypoint {}: {e}",
                path.display()
            )));
        }
    }

    Ok(())
}

fn chmod_executable(path: &Path) -> Result<(), BuildError> {
    let metadata = std::fs::metadata(path).map_err(|e| {
        BuildError::new(format!("inspect initrd entrypoint {}: {e}", path.display()))
    })?;
    let mut permissions = metadata.permissions();
    permissions.set_mode(permissions.mode() | 0o111);
    std::fs::set_permissions(path, permissions).map_err(|e| {
        BuildError::new(format!(
            "chmod +x initrd entrypoint {}: {e}",
            path.display()
        ))
    })
}

fn verify_static_init_binary(path: &Path) -> Result<(), BuildError> {
    let output = std::process::Command::new("file")
        .arg(path)
        .output()
        .map_err(|e| BuildError::new(format!("execute file {}: {e}", path.display())))?;
    if !output.status.success() {
        return Err(BuildError::new(format!(
            "file {} failed (exit {}): {}",
            path.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    info!(
        init = %path.display(),
        file = %stdout.trim(),
        "verified init binary file type"
    );

    let file_output = stdout.to_ascii_lowercase();
    if file_output.contains("shared object") || file_output.contains("dynamically linked") {
        return Err(BuildError::new(format!(
            "init binary {} is not static and may fail in initrd\nfile output: {}",
            path.display(),
            stdout.trim()
        )));
    }
    if !file_output.contains("statically linked") && !file_output.contains("static-pie linked") {
        return Err(BuildError::new(format!(
            "init binary {} is not reported as statically linked\nfile output: {}",
            path.display(),
            stdout.trim()
        )));
    }
    if !file_output.contains("elf") {
        return Err(BuildError::new(format!(
            "init binary {} is not an ELF executable\nfile output: {}",
            path.display(),
            stdout.trim()
        )));
    }

    Ok(())
}

fn verify_initrd_entrypoint_archive(initrd_path: &Path) -> Result<(), BuildError> {
    let listing = std::process::Command::new("sh")
        .arg("-c")
        .arg("(zstd -tq \"$INITRD\" 2>/dev/null && zstd -dc \"$INITRD\" || gzip -dc \"$INITRD\") | cpio -t --quiet")
        .env("INITRD", initrd_path)
        .output()
        .map_err(|e| BuildError::new(format!("execute initrd archive listing: {e}")))?;
    if !listing.status.success() {
        return Err(BuildError::new(format!(
            "initrd archive listing failed (exit {}): {}",
            listing.status,
            String::from_utf8_lossy(&listing.stderr)
        )));
    }

    let stdout = String::from_utf8_lossy(&listing.stdout);
    let entries = stdout
        .lines()
        .map(|line| line.trim_start_matches("./"))
        .collect::<Vec<_>>();
    if !entries.contains(&"init") {
        return Err(BuildError::new(format!(
            "normalized initrd {} does not contain /init",
            initrd_path.display()
        )));
    }
    if !entries.contains(&"utoy/utoy") {
        return Err(BuildError::new(format!(
            "normalized initrd {} does not contain /utoy/utoy",
            initrd_path.display()
        )));
    }
    Ok(())
}

async fn copy_cached_asset(
    asset_dir: &Path,
    output_path: &Path,
    names: &[&str],
) -> Result<PathBuf, BuildError> {
    let source_path = find_asset(asset_dir, names).await?;
    if let Some(parent) = output_path.parent() {
        ensure_dir(parent).await?;
    }
    tokio::fs::copy(&source_path, output_path)
        .await
        .map_err(|e| {
            BuildError::new(format!(
                "copy cached asset {} -> {}: {e}",
                source_path.display(),
                output_path.display()
            ))
        })?;
    Ok(output_path.to_path_buf())
}

async fn find_asset(asset_dir: &Path, names: &[&str]) -> Result<PathBuf, BuildError> {
    find_optional_asset(asset_dir, names).await?.ok_or_else(|| {
        BuildError::new(format!(
            "missing factory asset in {}: expected one of {}",
            asset_dir.display(),
            names.join(", ")
        ))
    })
}

async fn find_optional_asset(
    asset_dir: &Path,
    names: &[&str],
) -> Result<Option<PathBuf>, BuildError> {
    for name in names {
        let path = asset_dir.join(name);
        match tokio::fs::metadata(&path).await {
            Ok(metadata) if metadata.is_file() => return Ok(Some(path)),
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(BuildError::new(format!(
                    "inspect factory asset {}: {e}",
                    path.display()
                )));
            }
        }
    }

    let names = names
        .iter()
        .map(|name| name.to_string())
        .collect::<Vec<_>>();
    let asset_dir = asset_dir.to_path_buf();
    tokio::task::spawn_blocking(move || find_asset_recursive(&asset_dir, &names))
        .await
        .map_err(|e| BuildError::new(format!("join recursive asset lookup task: {e}")))?
}

async fn is_file(path: &Path) -> Result<bool, BuildError> {
    match tokio::fs::metadata(path).await {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(BuildError::new(format!("inspect {}: {e}", path.display()))),
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn find_asset_recursive(asset_dir: &Path, names: &[String]) -> Result<Option<PathBuf>, BuildError> {
    let mut stack = vec![asset_dir.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(BuildError::new(format!(
                    "read factory asset directory {}: {e}",
                    dir.display()
                )));
            }
        };

        for entry in entries {
            let entry = entry.map_err(|e| {
                BuildError::new(format!(
                    "read factory asset entry in {}: {e}",
                    dir.display()
                ))
            })?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(|e| {
                BuildError::new(format!("inspect factory asset {}: {e}", path.display()))
            })?;

            if file_type.is_dir() {
                stack.push(path);
                continue;
            }

            if file_type.is_file() {
                let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if names.iter().any(|name| name == file_name) {
                    return Ok(Some(path));
                }
            }
        }
    }

    Ok(None)
}

fn decode_base64(input: &str) -> Result<Vec<u8>, BuildError> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut chunk = [0u8; 4];
    let mut chunk_len = 0usize;

    for byte in input.bytes().filter(|b| !b.is_ascii_whitespace()) {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => 64,
            _ => return Err(BuildError::new("machine_config is not valid base64")),
        };

        chunk[chunk_len] = value;
        chunk_len += 1;
        if chunk_len == 4 {
            decode_base64_chunk(&chunk, &mut out)?;
            chunk_len = 0;
        }
    }

    if chunk_len != 0 {
        return Err(BuildError::new("machine_config base64 has invalid padding"));
    }

    Ok(out)
}

fn decode_base64_chunk(chunk: &[u8; 4], out: &mut Vec<u8>) -> Result<(), BuildError> {
    if chunk[0] == 64 || chunk[1] == 64 {
        return Err(BuildError::new("machine_config base64 has invalid padding"));
    }

    let triple = ((chunk[0] as u32) << 18)
        | ((chunk[1] as u32) << 12)
        | (if chunk[2] == 64 {
            0
        } else {
            (chunk[2] as u32) << 6
        })
        | (if chunk[3] == 64 { 0 } else { chunk[3] as u32 });

    out.push(((triple >> 16) & 0xff) as u8);
    if chunk[2] != 64 {
        out.push(((triple >> 8) & 0xff) as u8);
    }
    if chunk[3] != 64 {
        out.push((triple & 0xff) as u8);
    }

    Ok(())
}

async fn ensure_dir(path: &Path) -> Result<(), BuildError> {
    tokio::fs::create_dir_all(path)
        .await
        .map_err(|e| BuildError::new(format!("create directory {}: {e}", path.display())))
}

async fn copy_directory(source: &Path, destination: &Path) -> Result<(), BuildError> {
    let source = source.to_path_buf();
    let destination = destination.to_path_buf();
    tokio::task::spawn_blocking(move || copy_directory_blocking(&source, &destination))
        .await
        .map_err(|e| BuildError::new(format!("join asset directory copy: {e}")))?
}

fn copy_directory_blocking(source: &Path, destination: &Path) -> Result<(), BuildError> {
    std::fs::create_dir_all(destination)
        .map_err(|e| BuildError::new(format!("create copied asset directory: {e}")))?;
    for entry in std::fs::read_dir(source)
        .map_err(|e| BuildError::new(format!("read asset directory {}: {e}", source.display())))?
    {
        let entry = entry.map_err(|e| BuildError::new(format!("read asset entry: {e}")))?;
        let target = destination.join(entry.file_name());
        if entry
            .file_type()
            .map_err(|e| BuildError::new(format!("read asset entry type: {e}")))?
            .is_dir()
        {
            copy_directory_blocking(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target).map_err(|e| {
                BuildError::new(format!("copy asset {}: {e}", entry.path().display()))
            })?;
        }
    }
    Ok(())
}

async fn reset_dir(path: &Path) -> Result<(), BuildError> {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(BuildError::new(format!(
                "remove stale build directory {}: {e}",
                path.display()
            )));
        }
    }
    ensure_dir(path).await
}

fn hex_sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn workspace_root() -> PathBuf {
    if let Ok(path) = std::env::var("KATANA_FACTORY_WORKSPACE_ROOT") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest)
}
