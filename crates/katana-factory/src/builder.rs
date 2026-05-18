use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use tokio::process::Command;
use tracing::{info, warn};

use crate::models::{BuildError, BuildImageResponse, Schematic};

const FACTORY_ASSET_DIR: &str = "build/_factory/assets";
const DEFAULT_BASE_IMAGE: &str = "ghcr.io/anu8151/katana:v0.1.0";
const GRUB_MOD_DIR: &str = "/usr/lib/grub/i386-pc";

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
    let iso_root = work_dir.join("iso-root");
    let boot_dir = iso_root.join("boot");
    let grub_dir = boot_dir.join("grub");
    let loader_entries_dir = iso_root.join("loader/entries");
    let output_path = artifact_dir.join(format!("katana-custom-{id}.iso"));

    ensure_dir(&grub_dir).await?;
    ensure_dir(&loader_entries_dir).await?;

    let kernel_src = find_asset(asset_dir, &["vmlinuz", "kernel", "bzImage"]).await?;
    let rootfs_src = find_asset(asset_dir, &["rootfs.squashfs"]).await?;
    let initrd_path = work_dir.join("katana.initrd");

    tokio::fs::copy(&kernel_src, boot_dir.join("vmlinuz"))
        .await
        .map_err(|e| BuildError::new(format!("copy kernel asset: {e}")))?;
    tokio::fs::copy(&rootfs_src, boot_dir.join("rootfs.squashfs"))
        .await
        .map_err(|e| BuildError::new(format!("copy rootfs asset: {e}")))?;
    assemble_initrd(schematic, asset_dir, &initrd_path, work_dir).await?;
    tokio::fs::copy(&initrd_path, boot_dir.join("katana.initrd"))
        .await
        .map_err(|e| BuildError::new(format!("copy assembled initrd: {e}")))?;

    let kernel_args = kernel_cmdline(schematic);
    write_bootloader_configs(&iso_root, &kernel_args).await?;
    copy_optional_efi_assets(asset_dir, &iso_root).await?;
    let bios_boot = prepare_bios_boot(asset_dir, &iso_root, work_dir).await?;

    let mut cmd = Command::new("xorriso");
    cmd.arg("-as")
        .arg("mkisofs")
        .arg("-iso-level")
        .arg("4")
        .arg("-r")
        .arg("-J")
        .arg("-V")
        .arg("KATANA");

    if bios_boot {
        cmd.arg("-b")
            .arg("boot/grub/bios-eltorito.img")
            .arg("-no-emul-boot")
            .arg("-boot-load-size")
            .arg("4")
            .arg("-boot-info-table");

        let hybrid_mbr = Path::new(GRUB_MOD_DIR).join("boot_hybrid.img");
        if hybrid_mbr.is_file() {
            cmd.arg("--embedded-boot").arg(hybrid_mbr);
        }
    }

    let esp_img = iso_root.join("boot/esp.img");
    if esp_img.exists() {
        cmd.arg("-eltorito-alt-boot")
            .arg("--efi-boot")
            .arg("boot/esp.img")
            .arg("-efi-boot-part")
            .arg("--efi-boot-image");
    }

    cmd.arg("-c")
        .arg("boot/boot.cat")
        .arg("-o")
        .arg(&output_path)
        .arg(&iso_root);

    let output = cmd
        .output()
        .await
        .map_err(|e| BuildError::new(format!("execute xorriso: {e}")))?;
    if !output.status.success() {
        return Err(BuildError::new(format!(
            "xorriso failed with status {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    Ok(output_path)
}

async fn prepare_bios_boot(
    asset_dir: &Path,
    iso_root: &Path,
    work_dir: &Path,
) -> Result<bool, BuildError> {
    let grub_dir = iso_root.join("boot/grub");
    let bios_img_dst = grub_dir.join("bios-eltorito.img");

    if let Some(cached_bios_img) = find_optional_asset(asset_dir, &["bios-eltorito.img"]).await? {
        tokio::fs::copy(&cached_bios_img, &bios_img_dst)
            .await
            .map_err(|e| BuildError::new(format!("copy cached BIOS El Torito image: {e}")))?;
        info!(
            source = %cached_bios_img.display(),
            "using cached GRUB BIOS El Torito image"
        );
        return Ok(true);
    }

    let grub_mod_dir = Path::new(GRUB_MOD_DIR);
    if !grub_mod_dir.is_dir() {
        warn!(
            grub_mod_dir = GRUB_MOD_DIR,
            "GRUB i386-pc module directory not found; generated ISO will not BIOS boot"
        );
        return Ok(false);
    }

    let bios_img = work_dir.join("bios-eltorito.img");
    let output = Command::new("grub-mkimage")
        .arg("-O")
        .arg("i386-pc-eltorito")
        .arg("-d")
        .arg(grub_mod_dir)
        .arg("-o")
        .arg(&bios_img)
        .arg("-p")
        .arg("/boot/grub")
        .args([
            "biosdisk",
            "iso9660",
            "linux",
            "echo",
            "search",
            "normal",
            "search_label",
        ])
        .output()
        .await;

    match output {
        Ok(output) if output.status.success() => {
            copy_dir_recursive(grub_mod_dir, &grub_dir.join("i386-pc")).await?;
            tokio::fs::copy(&bios_img, &bios_img_dst)
                .await
                .map_err(|e| {
                    BuildError::new(format!("copy generated BIOS El Torito image: {e}"))
                })?;
            info!(
                image = %bios_img.display(),
                "generated GRUB BIOS El Torito image"
            );
            Ok(true)
        }
        Ok(output) => {
            warn!(
                status = %output.status,
                stderr = %String::from_utf8_lossy(&output.stderr),
                "grub-mkimage failed; generated ISO will not BIOS boot"
            );
            Ok(false)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warn!("grub-mkimage not found; generated ISO will not BIOS boot");
            Ok(false)
        }
        Err(e) => Err(BuildError::new(format!("execute grub-mkimage: {e}"))),
    }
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

async fn write_bootloader_configs(iso_root: &Path, kernel_args: &str) -> Result<(), BuildError> {
    let loader_conf = "default        katana.conf\ntimeout        3\neditor         yes\nauto-firmware  yes\nconsole-mode   keep\n";
    let entry_conf = format!(
        "title   Katana OS\nlinux   /boot/vmlinuz\ninitrd  /boot/katana.initrd\noptions {kernel_args}\n"
    );
    let grub_cfg = format!(
        "search --no-floppy --file --set=root /boot/katana.initrd\n\
         if serial --speed=115200 --unit=0 --word=8 --parity=no --stop=1; then\n\
         \x20   terminal_input  serial console\n\
         \x20   terminal_output serial console\n\
         fi\n\
         set default=0\n\
         set timeout=3\n\
         menuentry \"Katana OS\" {{\n\
         \x20   linux  /boot/vmlinuz {kernel_args}\n\
         \x20   initrd /boot/katana.initrd\n\
         }}\n"
    );

    tokio::fs::write(iso_root.join("loader/loader.conf"), loader_conf)
        .await
        .map_err(|e| BuildError::new(format!("write loader.conf: {e}")))?;
    tokio::fs::write(iso_root.join("loader/entries/katana.conf"), entry_conf)
        .await
        .map_err(|e| BuildError::new(format!("write systemd-boot entry: {e}")))?;
    tokio::fs::write(iso_root.join("boot/grub/grub.cfg"), grub_cfg)
        .await
        .map_err(|e| BuildError::new(format!("write grub.cfg: {e}")))?;

    Ok(())
}

async fn copy_optional_efi_assets(asset_dir: &Path, iso_root: &Path) -> Result<(), BuildError> {
    if let Some(esp_img) = find_optional_asset(asset_dir, &["esp.img"]).await? {
        ensure_dir(&iso_root.join("boot")).await?;
        tokio::fs::copy(&esp_img, iso_root.join("boot/esp.img"))
            .await
            .map_err(|e| BuildError::new(format!("copy cached ESP image: {e}")))?;
    }

    if let Some(bootx64) =
        find_optional_asset(asset_dir, &["BOOTX64.EFI", "systemd-bootx64.efi"]).await?
    {
        ensure_dir(&iso_root.join("EFI/BOOT")).await?;
        ensure_dir(&iso_root.join("EFI/systemd")).await?;
        tokio::fs::copy(&bootx64, iso_root.join("EFI/BOOT/BOOTX64.EFI"))
            .await
            .map_err(|e| BuildError::new(format!("copy BOOTX64.EFI: {e}")))?;
        tokio::fs::copy(&bootx64, iso_root.join("EFI/systemd/systemd-bootx64.efi"))
            .await
            .map_err(|e| BuildError::new(format!("copy systemd-bootx64.efi: {e}")))?;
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

fn kernel_cmdline(schematic: &Schematic) -> String {
    let mut args = vec![
        "earlycon=uart8250,io,0x3f8,115200".to_string(),
        "console=tty1".to_string(),
        "console=ttyS0,115200".to_string(),
        "loglevel=7".to_string(),
        "nokaslr".to_string(),
        "init=/usr/local/bin/katana-loader".to_string(),
        "KATANA_CGROUP_DIR=/sys/fs/cgroup/katana".to_string(),
        "panic=10".to_string(),
    ];
    args.extend(schematic.customization.kernel_args.iter().cloned());
    args.join(" ")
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

async fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<(), BuildError> {
    let source = source.to_path_buf();
    let destination = destination.to_path_buf();

    tokio::task::spawn_blocking(move || {
        if destination.exists() {
            std::fs::remove_dir_all(&destination).map_err(|e| {
                BuildError::new(format!(
                    "remove stale directory {}: {e}",
                    destination.display()
                ))
            })?;
        }
        std::fs::create_dir_all(&destination).map_err(|e| {
            BuildError::new(format!("create directory {}: {e}", destination.display()))
        })?;

        let mut stack = vec![(source.clone(), destination.clone())];
        while let Some((src_dir, dst_dir)) = stack.pop() {
            for entry in std::fs::read_dir(&src_dir).map_err(|e| {
                BuildError::new(format!("read directory {}: {e}", src_dir.display()))
            })? {
                let entry = entry.map_err(|e| {
                    BuildError::new(format!(
                        "read directory entry in {}: {e}",
                        src_dir.display()
                    ))
                })?;
                let src_path = entry.path();
                let dst_path = dst_dir.join(entry.file_name());
                let file_type = entry.file_type().map_err(|e| {
                    BuildError::new(format!(
                        "inspect directory entry {}: {e}",
                        src_path.display()
                    ))
                })?;

                if file_type.is_dir() {
                    std::fs::create_dir_all(&dst_path).map_err(|e| {
                        BuildError::new(format!("create directory {}: {e}", dst_path.display()))
                    })?;
                    stack.push((src_path, dst_path));
                } else if file_type.is_file() {
                    std::fs::copy(&src_path, &dst_path).map_err(|e| {
                        BuildError::new(format!(
                            "copy {} -> {}: {e}",
                            src_path.display(),
                            dst_path.display()
                        ))
                    })?;
                }
            }
        }

        Ok(())
    })
    .await
    .map_err(|e| BuildError::new(format!("join recursive directory copy task: {e}")))?
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("katana-factory lives under crates/")
        .to_path_buf()
}
