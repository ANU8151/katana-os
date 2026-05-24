use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use tracing::{info, warn};

use crate::models::{BuildError, BuildImageResponse, Schematic};

const FACTORY_ASSET_DIR: &str = "build/_factory/assets";
const DEFAULT_BASE_IMAGE: &str = "ghcr.io/anu8151/katana:v0.1.0";
const SYSTEMD_BOOTLOADER_NAMES: &[&str] = &["systemd-bootx64.efi", "BOOTX64.EFI"];
const SYSTEMD_BOOTLOADER_SYSTEM_PATHS: &[&str] = &[
    "/usr/lib/systemd/boot/efi/systemd-bootx64.efi",
    "/usr/lib/systemd/boot/efi/BOOTX64.EFI",
    "/usr/lib/systemd/boot/efi/systemd-bootx64.efi.signed",
    "/usr/lib/systemd/boot/efi/BOOTX64.EFI.signed",
];

pub async fn build_image(
    id: &str,
    format: &str,
    schematic: &Schematic,
) -> Result<BuildImageResponse, BuildError> {
    let workspace = workspace_root();
    let factory_dir = workspace.join("build/_factory");
    let schematic_dir = factory_dir.join("schematics");
    let artifact_dir = workspace.join("build/dist");
    let asset_dir = workspace.join(FACTORY_ASSET_DIR);
    let _work_dir_guard = tempfile::Builder::new()
        .prefix(&format!("katana-factory-{id}-"))
        .tempdir()
        .map_err(|e| BuildError::new(format!("create temporary build directory: {e}")))?;
    let work_dir = _work_dir_guard.path().to_path_buf();

    ensure_dir(&schematic_dir).await?;
    ensure_dir(&artifact_dir).await?;

    let schematic_path = schematic_dir.join(format!("{id}.json"));
    let schematic_json = serde_json::to_vec_pretty(schematic)
        .map_err(|e| BuildError::new(format!("serialize schematic: {e}")))?;
    tokio::fs::write(&schematic_path, schematic_json)
        .await
        .map_err(|e| BuildError::new(format!("write schematic: {e}")))?;

    let resolved_asset_dir = resolve_asset_dir(schematic, &asset_dir, &work_dir).await?;

    let artifact_path = match format {
        "iso" => assemble_iso(id, schematic, &resolved_asset_dir, &work_dir, &artifact_dir).await?,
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
        other => {
            return Err(BuildError::new(format!(
                "unsupported image format {other}; supported formats: iso, kernel, initramfs"
            )));
        }
    };

    Ok(BuildImageResponse {
        id: id.to_string(),
        format: format.to_string(),
        artifact_path: artifact_path.display().to_string(),
        schematic_path: schematic_path.display().to_string(),
    })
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
        return Ok(local_asset_dir.to_path_buf());
    }

    if let Some(oci_src) = schematic.oci_src.as_deref() {
        let asset_dir = work_dir.join("oci-assets");
        reset_dir(&asset_dir).await?;
        crate::registry::pull_katana_oci_assets(oci_src, &asset_dir).await?;
        validate_asset_dir(&asset_dir).await?;
        info!(
            oci_src = %oci_src,
            asset_dir = %asset_dir.display(),
            "Katana boot assets ready from OCI source"
        );
        return Ok(asset_dir);
    }

    match pull_oci_assets(schematic, work_dir).await {
        Ok(asset_dir) => Ok(asset_dir),
        Err(err) => {
            warn!(
                error = %err.message,
                asset_dir = %local_asset_dir.display(),
                "OCI base artifact pull failed; falling back to local factory assets"
            );
            Ok(local_asset_dir.to_path_buf())
        }
    }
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
        _ => (DEFAULT_BASE_IMAGE.to_string(), "default"),
    };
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

    let layers = crate::registry::pull_oci_layers(
        &image_ref,
        &[
            crate::registry::MEDIA_TYPE_KERNEL,
            crate::registry::MEDIA_TYPE_INITRD,
            crate::registry::MEDIA_TYPE_ROOTFS,
            crate::registry::MEDIA_TYPE_SYSTEMD_BOOT_EFI,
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

    validate_asset_dir(&asset_dir).await?;
    info!(
        image = %image_ref,
        asset_dir = %asset_dir.display(),
        "OCI base artifacts ready"
    );
    Ok(asset_dir)
}

async fn validate_asset_dir(asset_dir: &Path) -> Result<(), BuildError> {
    find_asset(asset_dir, &["vmlinuz", "kernel", "bzImage"]).await?;
    find_asset(asset_dir, &["rootfs.squashfs"]).await?;
    find_asset(asset_dir, &["initrd", "katana.initrd", "base.initrd"]).await?;
    Ok(())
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
        other if other.starts_with("application/vnd.katana.") => Some("katana-artifact.bin"),
        _ => None,
    }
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
    let bootloader_src = resolve_systemd_bootloader(asset_dir).await?;
    let build_dir = workspace_root().join("build");
    let initrd_path = build_dir.join("initrd");

    ensure_dir(&build_dir).await?;
    assemble_initrd(schematic, asset_dir, &initrd_path, work_dir).await?;
    tokio::fs::copy(&kernel_src, build_dir.join("vmlinuz"))
        .await
        .map_err(|e| BuildError::new(format!("stage build/vmlinuz for ISO: {e}")))?;
    tokio::fs::copy(&rootfs_src, build_dir.join("rootfs.squashfs"))
        .await
        .map_err(|e| BuildError::new(format!("stage build/rootfs.squashfs for ISO: {e}")))?;
    tokio::fs::copy(&bootloader_src, build_dir.join("systemd-bootx64.efi"))
        .await
        .map_err(|e| BuildError::new(format!("stage build/systemd-bootx64.efi for ISO: {e}")))?;

    let output_path = crate::iso::build_hybrid_iso(&build_dir).await?;
    let dist_path = artifact_dir.join(format!("katana-custom-{id}.iso"));
    tokio::fs::copy(&output_path, &dist_path)
        .await
        .map_err(|e| {
            BuildError::new(format!(
                "copy generated ISO {} -> {}: {e}",
                output_path.display(),
                dist_path.display()
            ))
        })?;
    Ok(dist_path)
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

async fn assemble_initrd(
    schematic: &Schematic,
    asset_dir: &Path,
    output_path: &Path,
    work_dir: &Path,
) -> Result<(), BuildError> {
    let base_initrd = find_asset(asset_dir, &["initrd", "katana.initrd", "base.initrd"]).await?;

    let Some(machine_config) = schematic.machine_config.as_deref() else {
        tokio::fs::copy(&base_initrd, output_path)
            .await
            .map_err(|e| {
                BuildError::new(format!(
                    "copy base initrd to {}: {e}",
                    output_path.display()
                ))
            })?;
        return Ok(());
    };

    let config_bytes = decode_base64(machine_config)?;
    let work_dir = work_dir.to_path_buf();
    let output_path = output_path.to_path_buf();

    tokio::task::spawn_blocking(move || {
        repack_initrd_with_config(&base_initrd, &config_bytes, &work_dir, &output_path)
    })
    .await
    .map_err(|e| BuildError::new(format!("join initrd repack task: {e}")))?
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
        "extracting base initrd via zcat | cpio -idm"
    );

    let extract = std::process::Command::new("sh")
        .arg("-c")
        .arg("zcat \"$INITRD\" | cpio -idm 2>&1")
        .env("INITRD", base_initrd)
        .current_dir(&unpack_dir)
        .output()
        .map_err(|e| BuildError::new(format!("execute zcat | cpio: {e}")))?;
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

    info!(
        output = %output_path.display(),
        "repacking unified initrd via find | cpio -o -H newc | gzip -9"
    );

    let repack = std::process::Command::new("sh")
        .arg("-c")
        .arg("find . | cpio -o -H newc | gzip -9 > \"$OUT\"")
        .env("OUT", output_path)
        .current_dir(&unpack_dir)
        .output()
        .map_err(|e| BuildError::new(format!("execute find | cpio | gzip: {e}")))?;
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

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("katana-factory lives under crates/")
        .to_path_buf()
}
